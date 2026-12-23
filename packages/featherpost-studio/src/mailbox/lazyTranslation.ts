import type { MailBridge, MessageIdentity, UiMessage, UiSnapshot } from "../bridge/types";
import { Store } from "../host/store";
import type { DocumentState } from "./document";
import type {
  TranslationController,
  TranslationState,
} from "./translationController";

export interface TranslationHandle {
  readonly available: boolean;
  readonly store: Store<TranslationState>;
  toggleTranslate(openTranslationSettings?: () => void): Promise<void>;
  showOriginal(): void;
  retranslate(openTranslationSettings?: () => void): Promise<void>;
  translate(
    forceRefresh?: boolean,
    openTranslationSettings?: () => void,
  ): Promise<void>;
  cancel(): void;
  dismissBanner(): void;
  ignoreDetectedLanguage(): Promise<void>;
}

interface MailboxStoreShape {
  selected: MessageIdentity | null;
  detail: UiMessage | null;
}

interface HostStoreShape {
  activeViewId: string;
  snapshot: UiSnapshot;
}

function initialTranslationState(available: boolean): TranslationState {
  return {
    available,
    messageKey: null,
    contentKind: null,
    documentToken: null,
    preference: null,
    providers: [],
    providersCatalogGeneration: 0,
    externalSupported: true,
    availability: {
      ready: false,
      reason: available ? "unconfigured" : "bridge_unavailable",
      providerId: "",
    },
    phase: "idle",
    detection: null,
    bannerDismissed: false,
    progress: null,
    htmlResult: null,
    plainResult: null,
    error: null,
    ignoringLanguage: false,
  };
}

/**
 * Lightweight entry proxy for `TranslationController`.
 *
 * Defers importing the 1,200-LoC `translationController.ts` module and avoids
 * firing translation preference/provider RPCs or Tauri event listeners during
 * cold boot while 0 emails are open. Automatically loads & binds on first
 * message selection or explicit translate invocation.
 */
export class LazyTranslationController implements TranslationHandle {
  readonly available: boolean;
  readonly store: Store<TranslationState>;

  private loaded: TranslationController | null = null;
  private loading: Promise<TranslationController | null> | null = null;
  private stopMirror: (() => void) | null = null;
  private stopLoadedBind: (() => void) | null = null;
  private stopped = false;
  private boundStores: {
    mailboxStore: Store<MailboxStoreShape>;
    documentStore: Store<DocumentState>;
    hostStore: Store<HostStoreShape>;
  } | null = null;

  constructor(private readonly bridge: MailBridge) {
    this.available = Boolean(bridge.settings.translation);
    this.store = new Store<TranslationState>(
      initialTranslationState(this.available),
    );
  }

  bindTo<
    M extends MailboxStoreShape,
    H extends HostStoreShape,
  >(
    mailboxStore: Store<M>,
    documentStore: Store<DocumentState>,
    hostStore: Store<H>,
  ): () => void {
    this.boundStores = {
      mailboxStore: mailboxStore as unknown as Store<MailboxStoreShape>,
      documentStore,
      hostStore: hostStore as unknown as Store<HostStoreShape>,
    };
    const maybeWake = () => {
      if (!this.available || this.stopped || this.loaded || this.loading) return;
      const snap = mailboxStore.getSnapshot();
      if (snap.selected !== null || snap.detail !== null) {
        void this.ensureLoaded();
      }
    };
    const stopWatch = mailboxStore.subscribe(maybeWake);
    maybeWake();
    return () => {
      stopWatch();
      this.stopLoadedBind?.();
      this.stopLoadedBind = null;
      this.boundStores = null;
    };
  }

  private ensureLoaded(): Promise<TranslationController | null> {
    if (!this.available || this.stopped) return Promise.resolve(null);
    if (this.loaded) return Promise.resolve(this.loaded);
    if (this.loading) return this.loading;
    this.loading = import("./translationController")
      .then(async ({ TranslationController }) => {
        if (this.stopped) return null;
        const real = new TranslationController(this.bridge);
        this.loaded = real;
        this.stopMirror = real.store.subscribe(() => {
          this.store.set(real.store.getSnapshot());
        });
        this.store.set(real.store.getSnapshot());
        if (this.boundStores) {
          this.stopLoadedBind = real.bindTo(
            this.boundStores.mailboxStore,
            this.boundStores.documentStore,
            this.boundStores.hostStore,
          );
        }
        await real.start();
        if (this.stopped) {
          real.stop();
          return null;
        }
        return real;
      })
      .catch(() => {
        this.loading = null;
        return null;
      });
    return this.loading;
  }

  stop(): void {
    this.stopped = true;
    this.stopMirror?.();
    this.stopMirror = null;
    this.stopLoadedBind?.();
    this.stopLoadedBind = null;
    this.loaded?.stop();
    this.loaded = null;
  }

  async toggleTranslate(openTranslationSettings?: () => void): Promise<void> {
    const real = await this.ensureLoaded();
    if (real) await real.toggleTranslate(openTranslationSettings);
  }

  showOriginal(): void {
    this.loaded?.showOriginal();
  }

  async retranslate(openTranslationSettings?: () => void): Promise<void> {
    const real = await this.ensureLoaded();
    if (real) await real.retranslate(openTranslationSettings);
  }

  async translate(
    forceRefresh = false,
    openTranslationSettings?: () => void,
  ): Promise<void> {
    const real = await this.ensureLoaded();
    if (real) await real.translate(forceRefresh, openTranslationSettings);
  }

  cancel(): void {
    this.loaded?.cancel();
  }

  dismissBanner(): void {
    this.loaded?.dismissBanner();
  }

  async ignoreDetectedLanguage(): Promise<void> {
    const real = await this.ensureLoaded();
    if (real) await real.ignoreDetectedLanguage();
  }
}
