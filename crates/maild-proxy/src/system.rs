//! OS system proxy detection (macOS SystemConfiguration, Windows Registry, Linux/env fallback),
//! macOS `SCDynamicStore` push-based proxy change watcher via `dispatch2`,
//! and cross-platform sleep-wake / network-interface change watcher (`NetworkPowerWatcher`).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(any(target_os = "macos", test))]
use crate::model::{normalize_host, ProxyEndpoint};
use crate::model::{parse_proxy_url_with_default_scheme, ProxyProtocol, SystemProxySnapshot};

/// Default debounce window for coalescing rapid network flaps and sleep-wake bursts.
pub const DEFAULT_NETWORK_POWER_DEBOUNCE: Duration = Duration::from_millis(500);

/// System network interface or power state transition that may invalidate idle sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkPowerEvent {
    /// Default IPv4/IPv6 route or network interface changed (e.g. Wi-Fi switch or VPN toggle).
    NetworkChanged,
    /// Host resumed from sleep or hibernation.
    SystemWake,
}

impl NetworkPowerEvent {
    /// Merge two events occurring within the same debounce burst (`SystemWake` takes priority).
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::SystemWake, _) | (_, Self::SystemWake) => Self::SystemWake,
            (Self::NetworkChanged, Self::NetworkChanged) => Self::NetworkChanged,
        }
    }
}

struct DebouncerState {
    pending: Option<(Instant, NetworkPowerEvent)>,
    stopped: bool,
}

/// Zero-polling cross-platform debouncer for OS network/power callbacks.
///
/// Coalesces rapid bursts of interface flaps or duplicate wake signals (`IOKit` +
/// `NSWorkspaceDidWakeNotification`) into a single callback invocation. Sleeps on a `Condvar`
/// with 0 Hz CPU wakeups when idle.
pub struct NetworkPowerDebouncer {
    debounce: Duration,
    state: Arc<(Mutex<DebouncerState>, Condvar)>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl NetworkPowerDebouncer {
    pub fn new(
        debounce: Duration,
        on_event: Arc<dyn Fn(NetworkPowerEvent) + Send + Sync>,
    ) -> Arc<Self> {
        let state = Arc::new((
            Mutex::new(DebouncerState {
                pending: None,
                stopped: false,
            }),
            Condvar::new(),
        ));
        let thread_state = Arc::clone(&state);
        let worker = std::thread::Builder::new()
            .name("featherpost-net-debounce".into())
            .spawn(move || {
                let (lock, cvar) = &*thread_state;
                loop {
                    let event_to_emit = {
                        let mut guard = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        loop {
                            if guard.stopped {
                                return;
                            }
                            let Some((deadline, event)) = guard.pending else {
                                guard = cvar
                                    .wait(guard)
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                continue;
                            };
                            let now = Instant::now();
                            if now >= deadline {
                                guard.pending = None;
                                break event;
                            }
                            let wait_for = deadline.saturating_duration_since(now);
                            let (next_guard, _) = cvar
                                .wait_timeout(guard, wait_for)
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard = next_guard;
                        }
                    };
                    (on_event)(event_to_emit);
                }
            })
            .ok();
        Arc::new(Self {
            debounce,
            state,
            worker: Mutex::new(worker),
        })
    }

    /// Record a raw network/wake notification; multiple calls within `debounce` coalesce into one.
    pub fn trigger(&self, event: NetworkPowerEvent) {
        let (lock, cvar) = &*self.state;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.stopped {
            return;
        }
        let deadline = Instant::now() + self.debounce;
        let merged = match guard.pending {
            Some((_, prev)) => prev.merge(event),
            None => event,
        };
        guard.pending = Some((deadline, merged));
        cvar.notify_one();
    }

    pub fn stop(&self) {
        let (lock, cvar) = &*self.state;
        {
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.stopped = true;
            guard.pending = None;
            cvar.notify_all();
        }
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for NetworkPowerDebouncer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Pure-Rust classifier for Windows `WM_POWERBROADCAST` messages (tested on all platforms).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn classify_windows_power_broadcast(
    msg: u32,
    wparam: usize,
) -> Option<NetworkPowerEvent> {
    const WM_POWERBROADCAST_ID: u32 = 0x0218;
    const PBT_APMRESUMESUSPEND_ID: usize = 0x0007;
    const PBT_APMRESUMEAUTOMATIC_ID: usize = 0x0012;
    if msg == WM_POWERBROADCAST_ID
        && matches!(wparam, PBT_APMRESUMEAUTOMATIC_ID | PBT_APMRESUMESUSPEND_ID)
    {
        Some(NetworkPowerEvent::SystemWake)
    } else {
        None
    }
}

/// Detect current system proxy settings for this OS, falling back to environment variables.
pub fn detect_system_proxy() -> SystemProxySnapshot {
    #[cfg(target_os = "macos")]
    {
        macos::detect()
    }
    #[cfg(target_os = "windows")]
    {
        windows::detect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        detect_from_current_env()
    }
}

/// Read system proxy settings solely from standard proxy environment variables.
pub fn detect_from_current_env() -> SystemProxySnapshot {
    system_proxy_from_env(|key| std::env::var(key).ok())
}

/// Parse proxy settings from environment variables (`ALL_PROXY`, `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY`).
pub fn system_proxy_from_env(get: impl Fn(&str) -> Option<String>) -> SystemProxySnapshot {
    let read_pair = |upper: &str, lower: &str| -> Option<String> {
        get(upper)
            .filter(|v| !v.trim().is_empty())
            .or_else(|| get(lower).filter(|v| !v.trim().is_empty()))
    };

    let mut http = read_pair("HTTP_PROXY", "http_proxy")
        .and_then(|raw| parse_proxy_url_with_default_scheme(&raw, ProxyProtocol::Http).ok());
    let mut https = read_pair("HTTPS_PROXY", "https_proxy")
        .and_then(|raw| parse_proxy_url_with_default_scheme(&raw, ProxyProtocol::Http).ok());
    let mut socks5 = None;

    if let Some(raw_all) = read_pair("ALL_PROXY", "all_proxy") {
        if let Ok(ep) = parse_proxy_url_with_default_scheme(&raw_all, ProxyProtocol::Socks5h) {
            match ep.protocol {
                ProxyProtocol::Socks5 | ProxyProtocol::Socks5h => {
                    socks5 = Some(ep);
                }
                ProxyProtocol::Http | ProxyProtocol::Https => {
                    if http.is_none() {
                        http = Some(ep.clone());
                    }
                    if https.is_none() {
                        https = Some(ep);
                    }
                }
            }
        }
    }

    let bypass = read_no_proxy_env(&get);
    let source = if http.is_some() || https.is_some() || socks5.is_some() {
        "env".to_string()
    } else {
        "none".to_string()
    };

    SystemProxySnapshot {
        http,
        https,
        socks5,
        bypass,
        exclude_simple_hostnames: false,
        pac_url: None,
        source,
    }
}

fn read_no_proxy_env(get: &impl Fn(&str) -> Option<String>) -> Vec<String> {
    let raw = get("NO_PROXY")
        .filter(|v| !v.trim().is_empty())
        .or_else(|| get("no_proxy").filter(|v| !v.trim().is_empty()));
    match raw {
        Some(value) => split_bypass_entries(&value),
        None => Vec::new(),
    }
}

fn split_bypass_entries(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw.split([',', ';']) {
        let trimmed = entry.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
fn merge_env_no_proxy(snapshot: &mut SystemProxySnapshot, get: impl Fn(&str) -> Option<String>) {
    for entry in read_no_proxy_env(&get) {
        if !snapshot.bypass.iter().any(|existing| existing == &entry) {
            snapshot.bypass.push(entry);
        }
    }
}

/// Pure-Rust parser for Windows `Internet Settings` registry values (tested on all platforms).
#[cfg(any(target_os = "windows", test))]
pub(crate) fn parse_windows_registry_proxy(
    proxy_enable: bool,
    proxy_server: Option<&str>,
    proxy_override: Option<&str>,
    auto_config_url: Option<&str>,
) -> SystemProxySnapshot {
    let mut snapshot = SystemProxySnapshot {
        source: "windows_registry".to_string(),
        ..Default::default()
    };

    if let Some(pac) = auto_config_url.map(str::trim).filter(|s| !s.is_empty()) {
        snapshot.pac_url = Some(pac.to_string());
    }

    if !proxy_enable {
        return snapshot;
    }

    if let Some(raw_override) = proxy_override {
        snapshot.bypass = split_bypass_entries(raw_override);
        if snapshot
            .bypass
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case("<local>"))
        {
            snapshot.exclude_simple_hostnames = true;
        }
    }

    let Some(server) = proxy_server.map(str::trim).filter(|s| !s.is_empty()) else {
        return snapshot;
    };

    if !server.contains('=') {
        // Single global `host:port` applies to HTTP & HTTPS as HTTP CONNECT.
        if let Ok(ep) = parse_proxy_url_with_default_scheme(server, ProxyProtocol::Http) {
            snapshot.http = Some(ep.clone());
            snapshot.https = Some(ep);
        }
        return snapshot;
    }

    for entry in server.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        let Some((scheme, value)) = entry.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match scheme.trim().to_ascii_lowercase().as_str() {
            "http" => {
                if let Ok(ep) = parse_proxy_url_with_default_scheme(value, ProxyProtocol::Http) {
                    snapshot.http = Some(ep);
                }
            }
            "https" => {
                if let Ok(ep) = parse_proxy_url_with_default_scheme(value, ProxyProtocol::Http) {
                    snapshot.https = Some(ep);
                }
            }
            "socks" | "socks5" | "socks5h" => {
                if let Ok(ep) = parse_proxy_url_with_default_scheme(value, ProxyProtocol::Socks5h) {
                    snapshot.socks5 = Some(ep);
                }
            }
            _ => {}
        }
    }

    snapshot
}

#[cfg(any(target_os = "macos", test))]
fn make_os_endpoint(
    protocol: ProxyProtocol,
    host: Option<String>,
    port: Option<i64>,
    user: Option<String>,
) -> Option<ProxyEndpoint> {
    let host = normalize_host(host?.trim()).ok()?;
    let port_raw = port?;
    let port = u16::try_from(port_raw).ok().filter(|p| *p != 0)?;
    let username = user
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty());
    Some(ProxyEndpoint {
        protocol,
        host,
        port,
        username,
        password: None,
    })
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, Weak};
    use std::time::Duration;

    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;
    use core_foundation_sys::array::CFArrayRef;
    use core_foundation_sys::base::{Boolean, CFAllocatorRef, CFIndex, CFRelease};
    use core_foundation_sys::dictionary::CFDictionaryRef;
    use core_foundation_sys::string::CFStringRef;
    use dispatch2::{DispatchQueue, DispatchRetained, DispatchTime};

    use super::{detect_from_current_env, make_os_endpoint, merge_env_no_proxy};
    use crate::model::{ProxyProtocol, SystemProxySnapshot};

    const GLOBAL_PROXIES_KEY: &str = "State:/Network/Global/Proxies";
    const GLOBAL_IPV4_KEY: &str = "State:/Network/Global/IPv4";
    const GLOBAL_IPV6_KEY: &str = "State:/Network/Global/IPv6";
    const WATCHER_DEBOUNCE: Duration = Duration::from_millis(500);

    // IOKit system power notification message constants (`<IOKit/IOMessage.h>`).
    const K_IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xE000_0270;
    const K_IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xE000_0280;
    const K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xE000_0300;

    type IoConnectT = u32;
    type IoObjectT = u32;
    type IoServiceT = u32;
    type IoNotificationPortRef = *mut c_void;
    type IoServiceInterestCallback =
        extern "C" fn(*mut c_void, IoServiceT, u32, *mut c_void);

    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            the_port_ref: *mut IoNotificationPortRef,
            callback: IoServiceInterestCallback,
            notifier: *mut IoObjectT,
        ) -> IoConnectT;
        fn IODeregisterForSystemPower(notifier: *mut IoObjectT) -> i32;
        fn IOAllowPowerChange(kernel_port: IoConnectT, notification_id: isize) -> i32;
        fn IOServiceClose(connect: IoConnectT) -> i32;
        fn IONotificationPortSetDispatchQueue(
            notify: IoNotificationPortRef,
            queue: *const c_void,
        );
        fn IONotificationPortDestroy(notify: IoNotificationPortRef);
    }

    type SCDynamicStoreRef = *const c_void;
    type SCDynamicStoreCallBack = extern "C" fn(SCDynamicStoreRef, CFArrayRef, *mut c_void);

    #[repr(C)]
    struct SCDynamicStoreContext {
        version: CFIndex,
        info: *mut c_void,
        retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<extern "C" fn(*const c_void)>,
        copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
    }

    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCDynamicStoreCopyProxies(store: SCDynamicStoreRef) -> CFDictionaryRef;
        fn SCDynamicStoreCreate(
            allocator: CFAllocatorRef,
            name: CFStringRef,
            callout: Option<SCDynamicStoreCallBack>,
            context: *mut SCDynamicStoreContext,
        ) -> SCDynamicStoreRef;
        fn SCDynamicStoreSetNotificationKeys(
            store: SCDynamicStoreRef,
            keys: CFArrayRef,
            patterns: CFArrayRef,
        ) -> Boolean;
        fn SCDynamicStoreSetDispatchQueue(
            store: SCDynamicStoreRef,
            queue: *const c_void,
        ) -> Boolean;
    }

    pub(super) fn detect() -> SystemProxySnapshot {
        let mut os_snapshot = read_system_configuration_proxies();
        merge_env_no_proxy(&mut os_snapshot, |k| std::env::var(k).ok());
        if os_snapshot.has_any_proxy() || os_snapshot.pac_url.is_some() {
            return os_snapshot;
        }
        let env_snapshot = detect_from_current_env();
        if env_snapshot.has_any_proxy() {
            return env_snapshot;
        }
        os_snapshot
    }

    fn read_system_configuration_proxies() -> SystemProxySnapshot {
        let mut snapshot = SystemProxySnapshot {
            source: "macos_system_configuration".to_string(),
            ..Default::default()
        };

        // SAFETY: passing NULL uses a one-shot default dynamic store session; returns +1 retained CFDictionary or NULL.
        let raw_dict = unsafe { SCDynamicStoreCopyProxies(ptr::null()) };
        if raw_dict.is_null() {
            return snapshot;
        }
        // SAFETY: `raw_dict` is a non-null +1 retained CFDictionaryRef from Copy rule.
        let dict: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_create_rule(raw_dict) };

        if dict_bool(&dict, "HTTPEnable") {
            snapshot.http = make_os_endpoint(
                ProxyProtocol::Http,
                dict_string(&dict, "HTTPProxy"),
                dict_i64(&dict, "HTTPPort"),
                dict_string(&dict, "HTTPUser"),
            );
        }
        if dict_bool(&dict, "HTTPSEnable") {
            // macOS "Secure Web Proxy (HTTPS)" uses plain HTTP CONNECT to the proxy server.
            snapshot.https = make_os_endpoint(
                ProxyProtocol::Http,
                dict_string(&dict, "HTTPSProxy"),
                dict_i64(&dict, "HTTPSPort"),
                dict_string(&dict, "HTTPSUser"),
            );
        }
        if dict_bool(&dict, "SOCKSEnable") {
            snapshot.socks5 = make_os_endpoint(
                ProxyProtocol::Socks5h,
                dict_string(&dict, "SOCKSProxy"),
                dict_i64(&dict, "SOCKSPort"),
                dict_string(&dict, "SOCKSUser"),
            );
        }

        snapshot.exclude_simple_hostnames = dict_bool(&dict, "ExcludeSimpleHostnames");
        snapshot.bypass = dict_string_array(&dict, "ExceptionsList");

        if dict_bool(&dict, "ProxyAutoConfigEnable") {
            snapshot.pac_url = dict_string(&dict, "ProxyAutoConfigURLString")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }

        snapshot
    }

    fn dict_i64(dict: &CFDictionary<CFString, CFType>, key: &'static str) -> Option<i64> {
        let cf_key = CFString::from_static_string(key);
        let value = dict.find(&cf_key)?;
        let number = value.downcast::<CFNumber>()?;
        number.to_i64()
    }

    fn dict_bool(dict: &CFDictionary<CFString, CFType>, key: &'static str) -> bool {
        dict_i64(dict, key).is_some_and(|v| v != 0)
    }

    fn dict_string(dict: &CFDictionary<CFString, CFType>, key: &'static str) -> Option<String> {
        let cf_key = CFString::from_static_string(key);
        let value = dict.find(&cf_key)?;
        let string = value.downcast::<CFString>()?;
        Some(string.to_string())
    }

    fn dict_string_array(dict: &CFDictionary<CFString, CFType>, key: &'static str) -> Vec<String> {
        let cf_key = CFString::from_static_string(key);
        let Some(value) = dict.find(&cf_key) else {
            return Vec::new();
        };
        let Some(array) = value.downcast::<CFArray>() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in array.iter() {
            // SAFETY: elements of `ExceptionsList` CFArray are valid CFTypeRef pointers borrowed from `array`.
            let cf_type = unsafe { CFType::wrap_under_get_rule(*item) };
            if let Some(s) = cf_type.downcast::<CFString>() {
                let text = s.to_string();
                let trimmed = text.trim();
                if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                    out.push(trimmed.to_string());
                }
            }
        }
        out
    }

    type ListenerFn = Arc<dyn Fn() + Send + Sync>;

    struct SharedStoreInner {
        next_id: AtomicU64,
        stopped: AtomicBool,
        proxy_listeners: Mutex<Vec<(u64, ListenerFn)>>,
        network_listeners: Mutex<Vec<(u64, ListenerFn)>>,
    }

    extern "C" fn retain_shared_context(info: *const c_void) -> *const c_void {
        if !info.is_null() {
            // SAFETY: `info` was created by `Arc::into_raw` on `Arc<SharedStoreInner>`.
            unsafe { Arc::increment_strong_count(info as *const SharedStoreInner) };
        }
        info
    }

    extern "C" fn release_shared_context(info: *const c_void) {
        if !info.is_null() {
            // SAFETY: balances `Arc::into_raw` / `retain_shared_context`.
            unsafe { Arc::decrement_strong_count(info as *const SharedStoreInner) };
        }
    }

    extern "C" fn shared_dynamic_store_callback(
        _store: SCDynamicStoreRef,
        changed_keys: CFArrayRef,
        info: *mut c_void,
    ) {
        if info.is_null() {
            return;
        }
        // SAFETY: `SCDynamicStoreContext` retains `Arc<SharedStoreInner>` for callback lifetime.
        let inner: Arc<SharedStoreInner> = unsafe {
            let ptr = info as *const SharedStoreInner;
            Arc::increment_strong_count(ptr);
            Arc::from_raw(ptr)
        };
        if inner.stopped.load(Ordering::Acquire) {
            return;
        }
        let mut proxy_changed = false;
        let mut network_changed = false;
        if !changed_keys.is_null() {
            // SAFETY: `changed_keys` is a valid CFArrayRef borrowed for the duration of the callback.
            let keys: CFArray<CFString> = unsafe { CFArray::wrap_under_get_rule(changed_keys) };
            for key in keys.iter() {
                let text = key.to_string();
                if text == GLOBAL_PROXIES_KEY {
                    proxy_changed = true;
                } else if text == GLOBAL_IPV4_KEY || text == GLOBAL_IPV6_KEY {
                    network_changed = true;
                }
            }
        } else {
            proxy_changed = true;
            network_changed = true;
        }

        if proxy_changed {
            let callbacks: Vec<ListenerFn> = inner
                .proxy_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect();
            for cb in callbacks {
                cb();
            }
        }
        if network_changed {
            let callbacks: Vec<ListenerFn> = inner
                .network_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|(_, cb)| Arc::clone(cb))
                .collect();
            for cb in callbacks {
                cb();
            }
        }
    }

    /// Single ref-counted macOS `SCDynamicStore` + serial `DispatchQueue` shared between
    /// [`SystemProxyWatcher`] (`Proxies`) and [`NetworkPowerWatcher`] (`IPv4`/`IPv6`).
    /// Tears down automatically when the last subscriber drops.
    struct SharedDynamicStore {
        queue: DispatchRetained<DispatchQueue>,
        store: SCDynamicStoreRef,
        inner: Arc<SharedStoreInner>,
    }

    // SAFETY: `SCDynamicStoreRef` is only accessed on creation and once in `Drop`.
    unsafe impl Send for SharedDynamicStore {}
    unsafe impl Sync for SharedDynamicStore {}

    static SHARED_DYNAMIC_STORE: Mutex<Option<Weak<SharedDynamicStore>>> = Mutex::new(None);

    impl SharedDynamicStore {
        fn acquire() -> Option<Arc<Self>> {
            let mut slot = SHARED_DYNAMIC_STORE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = slot.as_ref().and_then(Weak::upgrade) {
                return Some(existing);
            }

            let queue = DispatchQueue::new("com.featherpost.system-config-watcher", None);
            let queue_ptr = DispatchRetained::as_ptr(&queue).as_ptr().cast::<c_void>();
            let inner = Arc::new(SharedStoreInner {
                next_id: AtomicU64::new(1),
                stopped: AtomicBool::new(false),
                proxy_listeners: Mutex::new(Vec::new()),
                network_listeners: Mutex::new(Vec::new()),
            });

            let raw_info = Arc::into_raw(Arc::clone(&inner)) as *mut c_void;
            let mut context = SCDynamicStoreContext {
                version: 0,
                info: raw_info,
                retain: Some(retain_shared_context),
                release: Some(release_shared_context),
                copy_description: None,
            };
            let name = CFString::from_static_string("featherpost-system-config-watcher");
            // SAFETY: valid CFStringRef and stack-allocated SCDynamicStoreContext.
            let store = unsafe {
                SCDynamicStoreCreate(
                    ptr::null(),
                    name.as_concrete_TypeRef(),
                    Some(shared_dynamic_store_callback),
                    &mut context,
                )
            };
            // SAFETY: balances `Arc::into_raw` above (`SCDynamicStoreCreate` called `retain_shared_context`).
            unsafe { Arc::decrement_strong_count(raw_info as *const SharedStoreInner) };

            if store.is_null() {
                return None;
            }

            let keys = CFArray::from_CFTypes(&[
                CFString::from_static_string(GLOBAL_PROXIES_KEY),
                CFString::from_static_string(GLOBAL_IPV4_KEY),
                CFString::from_static_string(GLOBAL_IPV6_KEY),
            ]);
            // SAFETY: `store` and `keys` are valid CF objects.
            let keys_ok = unsafe {
                SCDynamicStoreSetNotificationKeys(
                    store,
                    keys.as_concrete_TypeRef(),
                    ptr::null(),
                )
            };
            let queue_ok = if keys_ok != 0 {
                // SAFETY: `store` is valid and `queue_ptr` is a valid retained `dispatch_queue_t`.
                unsafe { SCDynamicStoreSetDispatchQueue(store, queue_ptr) }
            } else {
                0
            };
            if keys_ok == 0 || queue_ok == 0 {
                // SAFETY: release failed dynamic store session.
                unsafe { CFRelease(store) };
                return None;
            }

            let shared = Arc::new(Self {
                queue,
                store,
                inner,
            });
            *slot = Some(Arc::downgrade(&shared));
            Some(shared)
        }

        fn subscribe_proxy(&self, listener: ListenerFn) -> u64 {
            let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
            self.inner
                .proxy_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((id, listener));
            id
        }

        fn unsubscribe_proxy(&self, id: u64) {
            self.inner
                .proxy_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(existing, _)| *existing != id);
        }

        fn subscribe_network(&self, listener: ListenerFn) -> u64 {
            let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
            self.inner
                .network_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((id, listener));
            id
        }

        fn unsubscribe_network(&self, id: u64) {
            self.inner
                .network_listeners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|(existing, _)| *existing != id);
        }

        #[cfg(test)]
        fn is_live() -> bool {
            SHARED_DYNAMIC_STORE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some()
        }
    }

    impl Drop for SharedDynamicStore {
        fn drop(&mut self) {
            self.inner.stopped.store(true, Ordering::Release);
            // SAFETY: detach dispatch queue and release the dynamic store session.
            unsafe {
                SCDynamicStoreSetDispatchQueue(self.store, ptr::null());
                CFRelease(self.store);
            }
        }
    }

    struct WatcherInner {
        queue: DispatchRetained<DispatchQueue>,
        pending_seq: AtomicU64,
        stopped: AtomicBool,
        last_snapshot: Mutex<SystemProxySnapshot>,
        reader: Arc<dyn Fn() -> SystemProxySnapshot + Send + Sync>,
        on_change: Arc<dyn Fn(SystemProxySnapshot) + Send + Sync>,
    }

    impl WatcherInner {
        fn schedule_refresh(self: &Arc<Self>) {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            let seq = self.pending_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            let when = DispatchTime::try_from(WATCHER_DEBOUNCE).unwrap_or(DispatchTime::NOW);
            let delayed = Arc::clone(self);
            let _ = self.queue.after(when, move || {
                if delayed.stopped.load(Ordering::Acquire) {
                    return;
                }
                if delayed.pending_seq.load(Ordering::Acquire) != seq {
                    return;
                }
                let next = (delayed.reader)();
                let changed = {
                    let mut guard = delayed.last_snapshot.lock().unwrap();
                    if *guard == next {
                        false
                    } else {
                        *guard = next.clone();
                        true
                    }
                };
                if changed && !delayed.stopped.load(Ordering::Acquire) {
                    (delayed.on_change)(next);
                }
            });
        }
    }

    /// Push-based macOS `SCDynamicStore` watcher for `State:/Network/Global/Proxies`.
    ///
    /// Shares the single `SCDynamicStore` session and serial `dispatch2` queue with
    /// [`NetworkPowerWatcher`] (500ms debounce, snapshot equality check, zero polling).
    pub struct SystemProxyWatcher {
        shared: Arc<SharedDynamicStore>,
        subscription_id: u64,
        inner: Arc<WatcherInner>,
    }

    impl SystemProxyWatcher {
        /// Start watching `State:/Network/Global/Proxies`. Returns `None` if SystemConfiguration
        /// refuses the store session (never panics).
        pub fn start(
            initial: SystemProxySnapshot,
            reader: Arc<dyn Fn() -> SystemProxySnapshot + Send + Sync>,
            on_change: Arc<dyn Fn(SystemProxySnapshot) + Send + Sync>,
        ) -> Option<Self> {
            let shared = SharedDynamicStore::acquire()?;
            let inner = Arc::new(WatcherInner {
                queue: shared.queue.clone(),
                pending_seq: AtomicU64::new(0),
                stopped: AtomicBool::new(false),
                last_snapshot: Mutex::new(initial),
                reader,
                on_change,
            });
            let cb_inner = Arc::clone(&inner);
            let subscription_id = shared.subscribe_proxy(Arc::new(move || {
                cb_inner.schedule_refresh();
            }));
            Some(Self {
                shared,
                subscription_id,
                inner,
            })
        }

        /// Return the latest cached system proxy snapshot without invoking `SCDynamicStoreCopyProxies`.
        pub fn snapshot(&self) -> SystemProxySnapshot {
            self.inner
                .last_snapshot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        #[cfg(test)]
        pub(super) fn shared_store_ptr(&self) -> usize {
            Arc::as_ptr(&self.shared) as usize
        }
    }

    impl Drop for SystemProxyWatcher {
        fn drop(&mut self) {
            self.inner.stopped.store(true, Ordering::Release);
            self.shared.unsubscribe_proxy(self.subscription_id);
        }
    }

    struct NetPowerContext {
        queue: DispatchRetained<DispatchQueue>,
        debounce: Duration,
        pending_seq: AtomicU64,
        pending_event: Mutex<Option<super::NetworkPowerEvent>>,
        on_event: Arc<dyn Fn(super::NetworkPowerEvent) + Send + Sync>,
        root_port: AtomicU64,
        stopped: AtomicBool,
    }

    impl NetPowerContext {
        fn trigger(self: &Arc<Self>, event: super::NetworkPowerEvent) {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            {
                let mut guard = self
                    .pending_event
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = Some(match *guard {
                    Some(prev) => prev.merge(event),
                    None => event,
                });
            }
            let seq = self.pending_seq.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
            let when = DispatchTime::try_from(self.debounce).unwrap_or(DispatchTime::NOW);
            let delayed = Arc::clone(self);
            let _ = self.queue.after(when, move || {
                if delayed.stopped.load(Ordering::Acquire) {
                    return;
                }
                if delayed.pending_seq.load(Ordering::Acquire) != seq {
                    return;
                }
                let event = delayed
                    .pending_event
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(event) = event {
                    if !delayed.stopped.load(Ordering::Acquire) {
                        (delayed.on_event)(event);
                    }
                }
            });
        }
    }

    extern "C" fn iokit_power_callback(
        refcon: *mut c_void,
        _service: IoServiceT,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        if refcon.is_null() {
            return;
        }
        // SAFETY: `refcon` is kept alive by `NetworkPowerWatcher` until `IODeregisterForSystemPower`
        // + `IONotificationPortDestroy` complete in `Drop`.
        let ctx: Arc<NetPowerContext> = unsafe {
            let ptr = refcon as *const NetPowerContext;
            Arc::increment_strong_count(ptr);
            Arc::from_raw(ptr)
        };
        let root_port = ctx.root_port.load(Ordering::Acquire) as IoConnectT;
        match message_type {
            K_IO_MESSAGE_CAN_SYSTEM_SLEEP | K_IO_MESSAGE_SYSTEM_WILL_SLEEP => {
                if root_port != 0 {
                    // SAFETY: immediately acknowledge sleep so the OS never stalls for 30s.
                    unsafe { IOAllowPowerChange(root_port, message_argument as isize) };
                }
            }
            K_IO_MESSAGE_SYSTEM_HAS_POWERED_ON if !ctx.stopped.load(Ordering::Acquire) => {
                ctx.trigger(super::NetworkPowerEvent::SystemWake);
            }
            _ => {}
        }
    }

    /// macOS push-based watcher for `State:/Network/Global/IPv4`, `State:/Network/Global/IPv6`,
    /// and IOKit system wake events (`kIOMessageSystemHasPoweredOn`), with external hook support
    /// for `NSWorkspaceDidWakeNotification` sharing the exact same serial `dispatch2` debouncer
    /// (zero extra OS threads) and consolidated `SCDynamicStore` session.
    pub struct NetworkPowerWatcher {
        _queue: DispatchRetained<DispatchQueue>,
        shared: Option<Arc<SharedDynamicStore>>,
        subscription_id: Option<u64>,
        io_root_port: IoConnectT,
        io_notify_port: IoNotificationPortRef,
        io_notifier: IoObjectT,
        io_refcon: *const NetPowerContext,
        ctx: Arc<NetPowerContext>,
    }

    // SAFETY: IOKit power notification handles are deregistered and released once during `Drop`.
    unsafe impl Send for NetworkPowerWatcher {}
    unsafe impl Sync for NetworkPowerWatcher {}

    impl NetworkPowerWatcher {
        pub fn start(on_event: Arc<dyn Fn(super::NetworkPowerEvent) + Send + Sync>) -> Self {
            Self::start_with_debounce(super::DEFAULT_NETWORK_POWER_DEBOUNCE, on_event)
        }

        pub fn start_with_debounce(
            debounce: Duration,
            on_event: Arc<dyn Fn(super::NetworkPowerEvent) + Send + Sync>,
        ) -> Self {
            // 1. Reuse the single consolidated `SCDynamicStore` + serial `DispatchQueue`.
            let shared = SharedDynamicStore::acquire();
            let queue = shared
                .as_ref()
                .map(|s| s.queue.clone())
                .unwrap_or_else(|| DispatchQueue::new("com.featherpost.network-power-watcher", None));
            let queue_ptr = DispatchRetained::as_ptr(&queue).as_ptr().cast::<c_void>();
            let ctx = Arc::new(NetPowerContext {
                queue: queue.clone(),
                debounce,
                pending_seq: AtomicU64::new(0),
                pending_event: Mutex::new(None),
                on_event,
                root_port: AtomicU64::new(0),
                stopped: AtomicBool::new(false),
            });

            let subscription_id = shared.as_ref().map(|store| {
                let net_ctx = Arc::clone(&ctx);
                store.subscribe_network(Arc::new(move || {
                    net_ctx.trigger(super::NetworkPowerEvent::NetworkChanged);
                }))
            });

            // 2. IOKit system sleep/wake notification on the same serial dispatch queue.
            let mut io_notify_port: IoNotificationPortRef = ptr::null_mut();
            let mut io_notifier: IoObjectT = 0;
            let io_refcon = Arc::into_raw(Arc::clone(&ctx));
            // SAFETY: valid output pointers and static callback function.
            let io_root_port = unsafe {
                IORegisterForSystemPower(
                    io_refcon as *mut c_void,
                    &mut io_notify_port,
                    iokit_power_callback,
                    &mut io_notifier,
                )
            };
            let final_io_refcon = if io_root_port != 0 && !io_notify_port.is_null() {
                ctx.root_port.store(u64::from(io_root_port), Ordering::Release);
                // SAFETY: attach IOKit notification port to our retained serial dispatch queue.
                unsafe { IONotificationPortSetDispatchQueue(io_notify_port, queue_ptr) };
                io_refcon
            } else {
                // SAFETY: release unused `Arc::into_raw` reference on failure.
                unsafe { Arc::decrement_strong_count(io_refcon) };
                ptr::null()
            };

            Self {
                _queue: queue,
                shared,
                subscription_id,
                io_root_port,
                io_notify_port,
                io_notifier,
                io_refcon: final_io_refcon,
                ctx,
            }
        }

        /// Inject an external wake/network signal (e.g. `NSWorkspaceDidWakeNotification`) into the
        /// same debounced pipeline so duplicate OS signals coalesce into 1 clean event.
        pub fn notify_external(&self, event: super::NetworkPowerEvent) {
            self.ctx.trigger(event);
        }

        #[cfg(test)]
        pub(super) fn shared_store_ptr(&self) -> Option<usize> {
            self.shared.as_ref().map(|s| Arc::as_ptr(s) as usize)
        }
    }

    #[cfg(test)]
    pub(super) fn shared_store_is_live() -> bool {
        SharedDynamicStore::is_live()
    }

    impl Drop for NetworkPowerWatcher {
        fn drop(&mut self) {
            self.ctx.stopped.store(true, Ordering::Release);
            *self
                .ctx
                .pending_event
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            if let (Some(shared), Some(id)) = (&self.shared, self.subscription_id.take()) {
                shared.unsubscribe_network(id);
            }
            if self.io_root_port != 0 {
                // SAFETY: deregister power notifier and close root power domain port.
                unsafe {
                    if !self.io_notify_port.is_null() {
                        IONotificationPortSetDispatchQueue(self.io_notify_port, ptr::null());
                    }
                    IODeregisterForSystemPower(&mut self.io_notifier);
                    IOServiceClose(self.io_root_port);
                    if !self.io_notify_port.is_null() {
                        IONotificationPortDestroy(self.io_notify_port);
                    }
                }
                self.io_root_port = 0;
                self.io_notify_port = ptr::null_mut();
            }
            if !self.io_refcon.is_null() {
                // SAFETY: balances `Arc::into_raw` after deregistration.
                unsafe { Arc::decrement_strong_count(self.io_refcon) };
                self.io_refcon = ptr::null();
            }
            self.shared = None;
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::{NetworkPowerWatcher, SystemProxyWatcher};

#[cfg(target_os = "windows")]
mod windows {
    use std::ptr;

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        REG_DWORD, REG_SZ, REG_VALUE_TYPE,
    };

    use super::{detect_from_current_env, merge_env_no_proxy, parse_windows_registry_proxy};
    use crate::model::SystemProxySnapshot;

    pub(super) fn detect() -> SystemProxySnapshot {
        let mut os_snapshot = read_registry_proxies();
        merge_env_no_proxy(&mut os_snapshot, |k| std::env::var(k).ok());
        if os_snapshot.has_any_proxy() || os_snapshot.pac_url.is_some() {
            return os_snapshot;
        }
        let env_snapshot = detect_from_current_env();
        if env_snapshot.has_any_proxy() {
            return env_snapshot;
        }
        os_snapshot
    }

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_registry_proxies() -> SystemProxySnapshot {
        let subkey = wide_null(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
        let mut key: HKEY = ptr::null_mut();
        // SAFETY: `subkey` is NUL-terminated UTF-16 and `key` is a valid output slot.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_READ,
                &mut key,
            )
        };
        if status != ERROR_SUCCESS {
            return SystemProxySnapshot {
                source: "windows_registry".to_string(),
                ..Default::default()
            };
        }

        let proxy_enable = read_reg_dword(key, "ProxyEnable").is_some_and(|v| v != 0);
        let proxy_server = read_reg_string(key, "ProxyServer");
        let proxy_override = read_reg_string(key, "ProxyOverride");
        let auto_config_url = read_reg_string(key, "AutoConfigURL");

        // SAFETY: `key` was successfully opened above.
        unsafe { RegCloseKey(key) };

        parse_windows_registry_proxy(
            proxy_enable,
            proxy_server.as_deref(),
            proxy_override.as_deref(),
            auto_config_url.as_deref(),
        )
    }

    fn read_reg_dword(key: HKEY, name: &str) -> Option<u32> {
        let wide_name = wide_null(name);
        let mut value_type: REG_VALUE_TYPE = 0;
        let mut data: u32 = 0;
        let mut data_len: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: output buffer matches `data_len`.
        let status = unsafe {
            RegQueryValueExW(
                key,
                wide_name.as_ptr(),
                ptr::null(),
                &mut value_type,
                (&mut data as *mut u32).cast::<u8>(),
                &mut data_len,
            )
        };
        if status == ERROR_SUCCESS && value_type == REG_DWORD {
            Some(data)
        } else {
            None
        }
    }

    fn read_reg_string(key: HKEY, name: &str) -> Option<String> {
        let wide_name = wide_null(name);
        let mut value_type: REG_VALUE_TYPE = 0;
        let mut byte_len: u32 = 0;
        // SAFETY: size query with NULL data pointer.
        let status = unsafe {
            RegQueryValueExW(
                key,
                wide_name.as_ptr(),
                ptr::null(),
                &mut value_type,
                ptr::null_mut(),
                &mut byte_len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_SZ || byte_len == 0 || byte_len > 64 * 1024
        {
            return None;
        }
        let u16_len = (byte_len as usize).div_ceil(2);
        let mut buf = vec![0u16; u16_len];
        let mut actual_len = (buf.len() * 2) as u32;
        // SAFETY: `buf` has `actual_len` bytes capacity.
        let status = unsafe {
            RegQueryValueExW(
                key,
                wide_name.as_ptr(),
                ptr::null(),
                &mut value_type,
                buf.as_mut_ptr().cast::<u8>(),
                &mut actual_len,
            )
        };
        if status != ERROR_SUCCESS || value_type != REG_SZ {
            return None;
        }
        let units = (actual_len as usize / 2).min(buf.len());
        let slice = &buf[..units];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        String::from_utf16(&slice[..end]).ok()
    }

    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, NO_ERROR, WPARAM};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        CancelMibChangeNotify2, MibInitialNotification, NotifyIpInterfaceChange,
        MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowLongPtrW, PostMessageW, PostQuitMessage, RegisterClassExW, SetWindowLongPtrW,
        TranslateMessage, UnregisterClassW, CREATESTRUCTW, GWLP_USERDATA, MSG, WM_CLOSE,
        WM_DESTROY, WM_NCCREATE, WNDCLASSEXW, WS_OVERLAPPED,
    };

    static WIN_CLASS_SEQ: AtomicU64 = AtomicU64::new(1);

    struct WinNetPowerContext {
        debouncer: Arc<super::NetworkPowerDebouncer>,
        stopped: AtomicBool,
    }

    unsafe extern "system" fn ip_interface_change_callback(
        caller_context: *const c_void,
        _row: *const MIB_IPINTERFACE_ROW,
        notification_type: MIB_NOTIFICATION_TYPE,
    ) {
        if caller_context.is_null() || notification_type == MibInitialNotification {
            return;
        }
        // SAFETY: `caller_context` remains valid until `CancelMibChangeNotify2` returns in `Drop`.
        let ctx = unsafe { &*(caller_context as *const WinNetPowerContext) };
        if !ctx.stopped.load(Ordering::Acquire) {
            ctx.debouncer.trigger(super::NetworkPowerEvent::NetworkChanged);
        }
    }

    #[allow(clippy::unnecessary_cast)]
    unsafe extern "system" fn power_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCCREATE => {
                let cs = lparam as *const CREATESTRUCTW;
                if !cs.is_null() {
                    // SAFETY: `CREATESTRUCTW.lpCreateParams` carries the `WinNetPowerContext` pointer.
                    let params = unsafe { (*cs).lpCreateParams };
                    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, params as _) };
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                0
            }
            _ => {
                if let Some(event) = super::classify_windows_power_broadcast(msg, wparam) {
                    // SAFETY: retrieve pointer stored on `WM_NCCREATE`.
                    let raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WinNetPowerContext;
                    if !raw.is_null() {
                        let ctx = unsafe { &*raw };
                        if !ctx.stopped.load(Ordering::Acquire) {
                            ctx.debouncer.trigger(event);
                        }
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    /// Windows native watcher for `NotifyIpInterfaceChange` (IPv4/IPv6 interface changes)
    /// and `WM_POWERBROADCAST` (`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`).
    pub struct NetworkPowerWatcher {
        ip_notify_handle: HANDLE,
        ip_ctx_ptr: *const WinNetPowerContext,
        power_hwnd: usize,
        power_thread: Option<std::thread::JoinHandle<()>>,
        ctx: Arc<WinNetPowerContext>,
    }

    // SAFETY: `HANDLE` and `HWND` are torn down once during `Drop` via thread-safe Win32 APIs
    // (`CancelMibChangeNotify2` and `PostMessageW(WM_CLOSE)`).
    unsafe impl Send for NetworkPowerWatcher {}
    unsafe impl Sync for NetworkPowerWatcher {}

    impl NetworkPowerWatcher {
        pub fn start(on_event: Arc<dyn Fn(super::NetworkPowerEvent) + Send + Sync>) -> Self {
            Self::start_with_debounce(super::DEFAULT_NETWORK_POWER_DEBOUNCE, on_event)
        }

        pub fn start_with_debounce(
            debounce: Duration,
            on_event: Arc<dyn Fn(super::NetworkPowerEvent) + Send + Sync>,
        ) -> Self {
            let debouncer = super::NetworkPowerDebouncer::new(debounce, on_event);
            let ctx = Arc::new(WinNetPowerContext {
                debouncer,
                stopped: AtomicBool::new(false),
            });

            // 1. Register `NotifyIpInterfaceChange` across IPv4 + IPv6 (`AF_UNSPEC`).
            let mut ip_notify_handle: HANDLE = ptr::null_mut();
            let raw_ip_ctx = Arc::into_raw(Arc::clone(&ctx));
            // SAFETY: valid callback and output handle slot.
            let status = unsafe {
                NotifyIpInterfaceChange(
                    AF_UNSPEC,
                    Some(ip_interface_change_callback),
                    raw_ip_ctx as *const c_void,
                    false,
                    &mut ip_notify_handle,
                )
            };
            let ip_ctx_ptr = if status == NO_ERROR && !ip_notify_handle.is_null() {
                raw_ip_ctx
            } else {
                // SAFETY: registration failed; release unused Arc reference.
                unsafe { Arc::decrement_strong_count(raw_ip_ctx) };
                ip_notify_handle = ptr::null_mut();
                ptr::null()
            };

            // 2. Spawn a hidden top-level message window to receive `WM_POWERBROADCAST`.
            // Note: top-level (`hwndParent = NULL`) is required because Windows does not
            // broadcast `WM_POWERBROADCAST` to `HWND_MESSAGE` child windows.
            let (hwnd_tx, hwnd_rx) = mpsc::channel::<usize>();
            let thread_ctx = Arc::clone(&ctx);
            let power_thread = std::thread::Builder::new()
                .name("featherpost-win-power".into())
                .spawn(move || {
                    let seq = WIN_CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
                    let class_name = wide_null(&format!("FeatherpostPowerWatcher_{seq}"));
                    let window_title = wide_null("FeatherpostPowerWatcher");
                    // SAFETY: NULL retrieves the current executable's HINSTANCE.
                    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
                    let wc = WNDCLASSEXW {
                        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                        lpfnWndProc: Some(power_wnd_proc),
                        hInstance: hinstance,
                        lpszClassName: class_name.as_ptr(),
                        ..Default::default()
                    };
                    // SAFETY: valid `WNDCLASSEXW` structure.
                    if unsafe { RegisterClassExW(&wc) } == 0 {
                        let _ = hwnd_tx.send(0);
                        return;
                    }
                    let ctx_ptr = Arc::as_ptr(&thread_ctx) as *const c_void;
                    // SAFETY: creates a hidden zero-size top-level window receiving power broadcasts.
                    let hwnd = unsafe {
                        CreateWindowExW(
                            0,
                            class_name.as_ptr(),
                            window_title.as_ptr(),
                            WS_OVERLAPPED,
                            0,
                            0,
                            0,
                            0,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            hinstance,
                            ctx_ptr,
                        )
                    };
                    let _ = hwnd_tx.send(hwnd as usize);
                    if !hwnd.is_null() {
                        let mut msg = MSG::default();
                        // SAFETY: standard Win32 message pump until `PostQuitMessage`.
                        while unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) } > 0 {
                            unsafe {
                                TranslateMessage(&msg);
                                DispatchMessageW(&msg);
                            }
                        }
                    }
                    // SAFETY: unregister class after window destruction.
                    unsafe { UnregisterClassW(class_name.as_ptr(), hinstance) };
                })
                .ok();
            let power_hwnd = hwnd_rx.recv().unwrap_or(0);

            Self {
                ip_notify_handle,
                ip_ctx_ptr,
                power_hwnd,
                power_thread,
                ctx,
            }
        }

        pub fn notify_external(&self, event: super::NetworkPowerEvent) {
            if !self.ctx.stopped.load(Ordering::Acquire) {
                self.ctx.debouncer.trigger(event);
            }
        }
    }

    impl Drop for NetworkPowerWatcher {
        fn drop(&mut self) {
            self.ctx.stopped.store(true, Ordering::Release);
            if !self.ip_notify_handle.is_null() {
                // SAFETY: `CancelMibChangeNotify2` synchronously blocks until all in-flight
                // callbacks complete, making it safe to release `ip_ctx_ptr` immediately after.
                unsafe { CancelMibChangeNotify2(self.ip_notify_handle) };
                self.ip_notify_handle = ptr::null_mut();
            }
            if !self.ip_ctx_ptr.is_null() {
                // SAFETY: balances `Arc::into_raw`.
                unsafe { Arc::decrement_strong_count(self.ip_ctx_ptr) };
                self.ip_ctx_ptr = ptr::null();
            }
            if self.power_hwnd != 0 {
                // SAFETY: ask the hidden message window to close and exit its message pump.
                unsafe { PostMessageW(self.power_hwnd as HWND, WM_CLOSE, 0, 0) };
                self.power_hwnd = 0;
            }
            if let Some(handle) = self.power_thread.take() {
                let _ = handle.join();
            }
            self.ctx.debouncer.stop();
        }
    }
}

#[cfg(target_os = "windows")]
pub use windows::NetworkPowerWatcher;

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod fallback {
    use std::sync::Arc;
    use std::time::Duration;

    use super::{NetworkPowerDebouncer, NetworkPowerEvent, DEFAULT_NETWORK_POWER_DEBOUNCE};

    /// Fallback watcher on non-macOS/non-Windows platforms (exposes the same debounced API).
    pub struct NetworkPowerWatcher {
        debouncer: Arc<NetworkPowerDebouncer>,
    }

    impl NetworkPowerWatcher {
        pub fn start(on_event: Arc<dyn Fn(NetworkPowerEvent) + Send + Sync>) -> Self {
            Self::start_with_debounce(DEFAULT_NETWORK_POWER_DEBOUNCE, on_event)
        }

        pub fn start_with_debounce(
            debounce: Duration,
            on_event: Arc<dyn Fn(NetworkPowerEvent) + Send + Sync>,
        ) -> Self {
            Self {
                debouncer: NetworkPowerDebouncer::new(debounce, on_event),
            }
        }

        pub fn notify_external(&self, event: NetworkPowerEvent) {
            self.debouncer.trigger(event);
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub use fallback::NetworkPowerWatcher;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn env_parser_handles_all_http_https_and_no_proxy() {
        let map: HashMap<&str, &str> = HashMap::from([
            ("HTTP_PROXY", "http://127.0.0.1:8080"),
            ("HTTPS_PROXY", "https://alice:secret@proxy.corp:8443"),
            ("ALL_PROXY", "socks5h://127.0.0.1:7890"),
            ("NO_PROXY", "localhost, .corp.example; 10.0.0.0/8"),
        ]);
        let snap = system_proxy_from_env(|k| map.get(k).map(|v| (*v).to_string()));
        assert_eq!(snap.source, "env");
        assert_eq!(snap.http.as_ref().unwrap().port, 8080);
        assert_eq!(snap.https.as_ref().unwrap().protocol, ProxyProtocol::Https);
        assert_eq!(snap.https.as_ref().unwrap().username.as_deref(), Some("alice"));
        assert_eq!(snap.socks5.as_ref().unwrap().protocol, ProxyProtocol::Socks5h);
        assert_eq!(snap.socks5.as_ref().unwrap().port, 7890);
        assert_eq!(snap.bypass, vec!["localhost", ".corp.example", "10.0.0.0/8"]);

        // Secret stripping removes password from effective_system views.
        let public = snap.without_secrets();
        assert_eq!(public.https.as_ref().unwrap().password, None);
    }

    #[test]
    fn windows_registry_parser_handles_single_and_per_protocol_values() {
        let single = parse_windows_registry_proxy(
            true,
            Some("127.0.0.1:7890"),
            Some("*.local;10.0.0.0/8;<local>"),
            Some("http://wpad.corp/proxy.pac"),
        );
        assert_eq!(single.http.as_ref().unwrap().port, 7890);
        assert_eq!(single.https.as_ref().unwrap().port, 7890);
        assert_eq!(single.socks5, None);
        assert!(single.exclude_simple_hostnames);
        assert_eq!(single.pac_url.as_deref(), Some("http://wpad.corp/proxy.pac"));

        let multi = parse_windows_registry_proxy(
            true,
            Some("http=10.0.0.1:8080;https=10.0.0.1:8443;socks=10.0.0.1:1080"),
            None,
            None,
        );
        assert_eq!(multi.http.as_ref().unwrap().port, 8080);
        assert_eq!(multi.https.as_ref().unwrap().port, 8443);
        assert_eq!(multi.https.as_ref().unwrap().protocol, ProxyProtocol::Http);
        assert_eq!(multi.socks5.as_ref().unwrap().port, 1080);
        assert_eq!(multi.socks5.as_ref().unwrap().protocol, ProxyProtocol::Socks5h);

        let disabled = parse_windows_registry_proxy(
            false,
            Some("127.0.0.1:7890"),
            Some("<local>"),
            Some("https://pac.example/a.pac"),
        );
        assert!(!disabled.has_any_proxy());
        assert_eq!(disabled.pac_url.as_deref(), Some("https://pac.example/a.pac"));
    }

    #[test]
    fn merge_no_proxy_deduplicates_entries() {
        let mut snap = SystemProxySnapshot {
            bypass: vec!["*.local".into()],
            ..Default::default()
        };
        merge_env_no_proxy(&mut snap, |k| {
            (k == "NO_PROXY").then(|| "*.local, .corp.example".into())
        });
        assert_eq!(snap.bypass, vec!["*.local", ".corp.example"]);
    }

    #[test]
    fn make_os_endpoint_validates_host_and_port() {
        assert!(make_os_endpoint(ProxyProtocol::Http, Some("".into()), Some(8080), None).is_none());
        assert!(make_os_endpoint(ProxyProtocol::Http, Some("127.0.0.1".into()), Some(0), None).is_none());
        let ep = make_os_endpoint(
            ProxyProtocol::Socks5h,
            Some("127.0.0.1".into()),
            Some(7890),
            Some("u".into()),
        )
        .unwrap();
        assert_eq!(ep.port, 7890);
        assert_eq!(ep.username.as_deref(), Some("u"));
    }

    #[cfg(target_os = "macos")]
    static SHARED_STORE_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_detect_and_watcher_lifecycle_do_not_panic() {
        use std::sync::Arc;

        let _guard = SHARED_STORE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snap = detect_system_proxy();
        assert!(!snap.source.is_empty());
        let watcher = SystemProxyWatcher::start(
            snap,
            Arc::new(detect_system_proxy),
            Arc::new(|_| {}),
        );
        drop(watcher);
    }

    #[test]
    fn network_power_debouncer_coalesces_burst_and_prefers_system_wake() {
        use std::sync::mpsc;

        let (tx, rx) = mpsc::channel();
        let debouncer = NetworkPowerDebouncer::new(
            Duration::from_millis(80),
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
        );
        // Rapid burst of mixed network flaps + wake notifications within 25ms.
        for i in 0..10 {
            debouncer.trigger(if i == 4 {
                NetworkPowerEvent::SystemWake
            } else {
                NetworkPowerEvent::NetworkChanged
            });
            std::thread::sleep(Duration::from_millis(3));
        }

        let first = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("coalesced event delivered");
        assert_eq!(first, NetworkPowerEvent::SystemWake);
        // No second spurious event should follow.
        assert!(
            rx.recv_timeout(Duration::from_millis(180)).is_err(),
            "burst must coalesce into exactly 1 event"
        );
    }

    #[test]
    fn windows_power_broadcast_classifier_matches_resume_messages() {
        assert_eq!(
            classify_windows_power_broadcast(0x0218, 0x0012),
            Some(NetworkPowerEvent::SystemWake)
        );
        assert_eq!(
            classify_windows_power_broadcast(0x0218, 0x0007),
            Some(NetworkPowerEvent::SystemWake)
        );
        assert_eq!(classify_windows_power_broadcast(0x0218, 0x0004), None);
        assert_eq!(classify_windows_power_broadcast(0x0010, 0x0012), None);
    }

    #[test]
    fn network_power_watcher_lifecycle_and_external_notify() {
        use std::sync::mpsc;

        #[cfg(target_os = "macos")]
        let _guard = SHARED_STORE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let (tx, rx) = mpsc::channel();
        let watcher = NetworkPowerWatcher::start_with_debounce(
            Duration::from_millis(50),
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
        );
        watcher.notify_external(NetworkPowerEvent::NetworkChanged);
        watcher.notify_external(NetworkPowerEvent::SystemWake);
        let received = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("external wake delivered");
        assert_eq!(received, NetworkPowerEvent::SystemWake);
        drop(watcher);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_proxy_and_network_watchers_share_one_dynamic_store_and_teardown_cleanly() {
        use std::sync::mpsc;

        let _guard = SHARED_STORE_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snap = detect_system_proxy();
        let proxy = SystemProxyWatcher::start(
            snap,
            Arc::new(detect_system_proxy),
            Arc::new(|_| {}),
        )
        .expect("SystemProxyWatcher should acquire shared SCDynamicStore");
        let (tx, rx) = mpsc::channel();
        let net = NetworkPowerWatcher::start_with_debounce(
            Duration::from_millis(40),
            Arc::new(move |ev| {
                let _ = tx.send(ev);
            }),
        );
        assert_eq!(
            Some(proxy.shared_store_ptr()),
            net.shared_store_ptr(),
            "proxy and network watchers must share one consolidated SCDynamicStore"
        );
        // Dropping proxy must keep network watcher functioning cleanly.
        drop(proxy);
        assert!(macos::shared_store_is_live());
        net.notify_external(NetworkPowerEvent::NetworkChanged);
        net.notify_external(NetworkPowerEvent::SystemWake);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            NetworkPowerEvent::SystemWake
        );
        drop(net);
        assert!(
            !macos::shared_store_is_live(),
            "shared SCDynamicStore must tear down when the last subscriber drops"
        );
    }
}
