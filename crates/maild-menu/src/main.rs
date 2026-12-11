#[cfg(any(target_os = "macos", test))]
mod locale;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod pasteboard;
#[cfg(any(target_os = "macos", test))]
mod state;
#[cfg(any(target_os = "macos", all(test, unix)))]
mod subscriber;

#[cfg(target_os = "macos")]
fn main() {
    macos::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("{}: unsupported platform", maild_brand::MENU_BIN);
    std::process::exit(1);
}
