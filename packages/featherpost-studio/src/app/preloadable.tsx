import { m } from "@featherpost/i18n/messages";
import {
  useEffect,
  useState,
  type ComponentType,
  type ReactNode,
} from "react";

export interface PreloadableOptions {
  fallback?: () => ReactNode;
  onBack?: () => void;
}

export type PreloadableComponent<P extends object> = ComponentType<P> & {
  /** Pure module preload: imports the JS/CSS chunk without instantiating controllers or firing RPCs. */
  preload(): Promise<ComponentType<P> | null>;
  isLoaded(): boolean;
};

export function PageSkeleton({
  fullscreen = false,
  label,
}: {
  fullscreen?: boolean;
  label?: string;
}) {
  return (
    <div
      className={`fp-view-skeleton${fullscreen ? " is-fullscreen" : ""}`}
      role="status"
      aria-label={label ?? m.studio_settings_loading()}
    >
      <div className="fp-view-skeleton-head">
        <span className="fp-sk" style={{ width: "160px", height: "22px" }} />
        <span className="fp-sk fp-sk-soft" style={{ width: "260px", height: "12px" }} />
      </div>
      <div className="fp-view-skeleton-body">
        <div className="fp-view-skeleton-row">
          <span className="fp-sk" style={{ width: "36%", height: "13px" }} />
          <span className="fp-sk fp-sk-soft" style={{ width: "68%", height: "11px" }} />
        </div>
        <div className="fp-view-skeleton-row">
          <span className="fp-sk" style={{ width: "28%", height: "13px" }} />
          <span className="fp-sk fp-sk-soft" style={{ width: "56%", height: "11px" }} />
        </div>
        <div className="fp-view-skeleton-row">
          <span className="fp-sk" style={{ width: "42%", height: "13px" }} />
          <span className="fp-sk fp-sk-soft" style={{ width: "74%", height: "11px" }} />
        </div>
      </div>
    </div>
  );
}

export function SectionSkeleton({ label }: { label?: string } = {}) {
  return (
    <div
      className="fp-section-skeleton"
      role="status"
      aria-label={label ?? m.studio_settings_loading()}
    >
      <div className="fp-view-skeleton-row">
        <span className="fp-sk" style={{ width: "34%", height: "13px" }} />
        <span className="fp-sk fp-sk-soft" style={{ width: "64%", height: "11px" }} />
      </div>
      <div className="fp-view-skeleton-row">
        <span className="fp-sk" style={{ width: "26%", height: "13px" }} />
        <span className="fp-sk fp-sk-soft" style={{ width: "52%", height: "11px" }} />
      </div>
      <div className="fp-view-skeleton-row">
        <span className="fp-sk" style={{ width: "40%", height: "13px" }} />
        <span className="fp-sk fp-sk-soft" style={{ width: "70%", height: "11px" }} />
      </div>
    </div>
  );
}

export function PopoverSkeleton() {
  return (
    <div
      className="fp-popover-skeleton"
      role="status"
      aria-label={m.studio_settings_loading()}
    >
      <span className="fp-sk" style={{ width: "42%", height: "13px" }} />
      <span className="fp-sk fp-sk-soft" style={{ width: "100%", height: "32px" }} />
      <span className="fp-sk fp-sk-soft" style={{ width: "100%", height: "32px" }} />
      <span className="fp-sk fp-sk-soft" style={{ width: "76%", height: "32px" }} />
    </div>
  );
}

export function LoadErrorFallback({
  onRetry,
  onBack,
}: {
  onRetry: () => void;
  onBack?: () => void;
}) {
  return (
    <div className="fp-load-error" role="alert">
      <p>{m.common_bridge_error_failed()}</p>
      <div className="fp-load-error-actions">
        <button type="button" className="primary-button" onClick={onRetry}>
          {m.studio_list_retry()}
        </button>
        {onBack && (
          <button type="button" className="text-button" onClick={onBack}>
            {m.studio_settings_back()}
          </button>
        )}
      </div>
    </div>
  );
}

/**
 * Wraps a dynamically imported React component so that:
 * 1. Once preloaded/cached, subsequent renders are 100% synchronous (zero Suspense,
 *    avoiding React's 300ms `FALLBACK_THROTTLE_MS` reveal delay on first view switch).
 * 2. On cold renders, transitions straight from the sized skeleton to the loaded view
 *    on microtask completion without Suspense throttling, and exposes retry recovery
 *    instead of stranding the workspace blank if a dynamic import rejects.
 */
export function preloadable<P extends object>(
  load: () => Promise<ComponentType<P>>,
  options?: PreloadableOptions,
): PreloadableComponent<P> {
  let resolved: ComponentType<P> | null = null;
  let inFlight: Promise<ComponentType<P>> | null = null;

  const ensure = (): Promise<ComponentType<P>> => {
    if (resolved) return Promise.resolve(resolved);
    if (inFlight) return inFlight;
    const task = load().then(
      (component) => {
        resolved = component;
        inFlight = null;
        return component;
      },
      (error) => {
        inFlight = null;
        throw error;
      },
    );
    inFlight = task;
    return task;
  };

  function Preloadable(props: P) {
    // Fast path: synchronous render when module is already cached (0ms, no Suspense).
    const [Component, setComponent] = useState<ComponentType<P> | null>(
      () => resolved,
    );
    const [failed, setFailed] = useState(false);
    const [attempt, setAttempt] = useState(0);

    const active = resolved ?? Component;

    useEffect(() => {
      if (active) return;
      let alive = true;
      setFailed(false);
      void ensure().then(
        (loaded) => {
          if (alive) setComponent(() => loaded);
        },
        () => {
          if (alive) setFailed(true);
        },
      );
      return () => {
        alive = false;
      };
    }, [active, attempt]);

    if (active) {
      const Resolved = active;
      return <Resolved {...props} />;
    }
    if (failed) {
      return (
        <LoadErrorFallback
          onRetry={() => setAttempt((n) => n + 1)}
          onBack={options?.onBack}
        />
      );
    }
    return options?.fallback ? <>{options.fallback()}</> : null;
  }

  Preloadable.preload = (): Promise<ComponentType<P> | null> =>
    ensure().catch(() => null);
  Preloadable.isLoaded = (): boolean => resolved !== null;

  return Preloadable;
}
