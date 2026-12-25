import { m } from "@featherpost/i18n/messages";
import { memo, useEffect, useMemo, useRef, useState } from "react";
import { preloadable } from "./app/preloadable";
import {
  StudioDropdownMenu,
  StudioDropdownMenuItem,
} from "./app/DropdownMenu";
import type { Host } from "./host/host";
import { Store } from "./host/store";
import { useDarkShell } from "./app/theme";
import {
  readingDocumentUrl,
  translatedReadingDocumentUrl,
} from "./readingTheme";
import { shallowEqual, useStore } from "./host/hooks";
import { useUiLocale } from "./i18n";
import { Icon } from "./app/Icon";
import { compatBlocksWrites } from "./bridge/types";
import {
  messageKey,
  type MailboxController,
} from "./mailbox/controller";
import {
  presentation,
  type DocumentController,
} from "./mailbox/document";
import type { TranslationState } from "./mailbox/translationController";
import type { TranslationHandle } from "./mailbox/lazyTranslation";
import {
  displayName,
  addressOnly,
  fullDate,
} from "./mailbox/format";
import {
  AttachmentStrip,
  LinkSheet,
  MutedThreadBanner,
  OtpBar,
  RemoteBanner,
  UnsubscribeBanner,
  UnsubscribeSheet,
} from "./mailbox/ReaderParts";
import {
  senderRulePreset,
  toggleThreadMute,
  type RuleEditorPreset,
} from "./declutter";
import { Thread } from "./mailbox/Thread";
import { detectOtpCode } from "./mailbox/otp";
import {
  preloadComposeRuntime,
  unwrapComposeController,
  type ComposeHandle,
} from "./compose/lazyModule";
import { sourceKey } from "./compose/types";
import { useContextMenu } from "./ContextMenu";
import { addressMenu, messageMenu } from "./menus";
import { useStudioActions } from "./studioActions";
import { useMailMenu } from "./Workspace";
import { ShortcutKeys } from "./ShortcutKeys";
import { formatAriaKeyShortcuts, STUDIO_SHORTCUT_KEYS } from "./shortcuts";
import { StudioTooltip } from "./ui/Tooltip";

const PreloadableEditor = preloadable(() =>
  import("./compose/Editor").then((mod) => mod.Editor),
);
const PreloadableRuleEditorDialog = preloadable(() =>
  import("./settings/RuleEditorDialog").then((mod) => mod.RuleEditorDialog),
);
const PreloadableTranslationBanner = preloadable(() =>
  import("./mailbox/TranslationBanner").then((mod) => mod.TranslationBanner),
);

const EMPTY_TRANSLATION_STORE = new Store<TranslationState>({
  available: false,
  messageKey: null,
  contentKind: null,
  documentToken: null,
  preference: null,
  providers: [],
  providersCatalogGeneration: 0,
  externalSupported: true,
  availability: { ready: false, reason: "bridge_unavailable", providerId: "" },
  phase: "idle",
  detection: null,
  bannerDismissed: false,
  progress: null,
  htmlResult: null,
  plainResult: null,
  error: null,
  ignoringLanguage: false,
});

function translateButtonTooltip(t: TranslationState): string {
  if (t.phase === "translating") return m.studio_reader_translate_cancel();
  if (t.phase === "translated") return m.studio_reader_translate_original();
  if (!t.availability.ready) {
    switch (t.availability.reason) {
      case "disabled":
        return m.studio_reader_translate_tooltip_disabled();
      case "offline":
        return m.studio_reader_translate_tooltip_offline();
      case "unregistered":
        return m.studio_reader_translate_tooltip_unregistered();
      case "unconfigured":
      case "config_unhealthy":
      case "external_unsupported":
        return m.studio_reader_translate_tooltip_unconfigured();
      default:
        return m.studio_reader_translate();
    }
  }
  return m.studio_reader_translate();
}

export function ReaderMoreMenu({
  seen,
  threadOpen,
  threadMuted,
  canToggleSeen,
  canOpenThread,
  canToggleMute,
  canAutoArchiveSender,
  onToggleSeen,
  onOpenThread,
  onToggleMute,
  onAutoArchiveSender,
}: {
  seen?: boolean;
  threadOpen: boolean;
  threadMuted?: boolean;
  canToggleSeen: boolean;
  canOpenThread: boolean;
  canToggleMute?: boolean;
  canAutoArchiveSender?: boolean;
  onToggleSeen(): void;
  onOpenThread(): void;
  onToggleMute?(): void;
  onAutoArchiveSender?(): void;
}) {
  useUiLocale();
  return (
    <StudioDropdownMenu
      className="reader-menu"
      contentClassName="reader-menu-panel"
      align="start"
      trigger={
        <StudioTooltip
          label={m.studio_reader_more()}
          roleType="label"
          side="bottom"
        >
          <button
            type="button"
            className="icon-button"
            aria-label={m.studio_reader_more()}
          >
            <Icon name="more" />
          </button>
        </StudioTooltip>
      }
    >
      <StudioDropdownMenuItem disabled={!canToggleSeen} onSelect={onToggleSeen}>
        {seen ? m.studio_reader_mark_unread() : m.studio_reader_mark_read()}
      </StudioDropdownMenuItem>
      <StudioDropdownMenuItem disabled={!canOpenThread} onSelect={onOpenThread}>
        {threadOpen
          ? m.studio_reader_thread_hide()
          : m.studio_reader_thread_show()}
      </StudioDropdownMenuItem>
      {onToggleMute && (
        <StudioDropdownMenuItem disabled={!canToggleMute} onSelect={onToggleMute}>
          {threadMuted
            ? m.studio_reader_unmute_thread()
            : m.studio_reader_mute_thread()}
        </StudioDropdownMenuItem>
      )}
      {onAutoArchiveSender && (
        <StudioDropdownMenuItem
          disabled={!canAutoArchiveSender}
          onSelect={onAutoArchiveSender}
        >
          {m.studio_reader_auto_archive_sender()}
        </StudioDropdownMenuItem>
      )}
    </StudioDropdownMenu>
  );
}

export const ReadingPane = memo(function ReadingPane({
  host,
  controller,
  documents,
  composer,
  translation,
  onOpenRuleEditor,
}: {
  host: Host;
  controller: MailboxController;
  documents: DocumentController;
  composer: ComposeHandle;
  translation?: TranslationHandle;
  onOpenRuleEditor?: (preset: RuleEditorPreset) => void;
}) {
  useUiLocale();
  // Granular selector: ignores checked/checkedKeys/loadingRows/loadingMore/syncNotice/foldersVersion
  // so list checkboxes and background pagination never re-render the reading pane.
  const s = useStore(
    controller.store,
    (state) => {
      const selectedRow = state.selectedRow;
      const remote = Boolean(selectedRow && controller.isRemote(selectedRow));
      const navRows = remote ? state.remote.rows : state.rows;
      const navigationTotal = remote ? navRows.length : state.total;
      const selectedKey = selectedRow ? messageKey(selectedRow) : null;
      const index = selectedKey
        ? navRows.findIndex((r) => messageKey(r) === selectedKey)
        : -1;
      const canStepNext =
        Boolean(selectedRow) &&
        (index < navRows.length - 1 || (!remote && controller.canLoadMore));
      return {
        selectedRow,
        detail: state.detail,
        loadingDetail: state.loadingDetail,
        detailError: state.detailError,
        threadOpen: state.threadOpen,
        busy: state.busy,
        snapshotPhase: state.snapshot.phase,
        snapshotCompat: state.snapshot.compat,
        accounts: state.snapshot.accounts,
        profiles: state.profiles,
        index,
        navigationTotal,
        canStepNext,
      };
    },
    shallowEqual,
  ),
    d = useStore(documents.store),
    inlineCompose = useStore(
      composer.store,
      (c) => ({ inline: c.inline, source: c.source }),
      shallowEqual,
    ),
    t = useStore(translation ? translation.store : EMPTY_TRANSLATION_STORE);
  const row = s.selectedRow,
    detail = s.detail,
    body = presentation(detail, d);
  const dark = useDarkShell(useStore(host.state, (h) => h.preferences.theme));
  const [originalFor, setOriginalFor] = useState<string | null>(null);
  const [unsubscribeOpen, setUnsubscribeOpen] = useState(false);
  const [muting, setMuting] = useState(false);
  const [localRulePreset, setLocalRulePreset] =
    useState<RuleEditorPreset | null>(null);
  const originalColors = !!row && originalFor === messageKey(row);
  const activeMessageKey = row ? messageKey(row) : null;
  const previewTriggeredRef = useRef(false);
  useEffect(() => {
    if (detail && translation?.available) {
      void PreloadableTranslationBanner.preload();
    }
  }, [detail !== null, translation?.available]);
  useEffect(() => {
    setUnsubscribeOpen(false);
    return () => {
      if (previewTriggeredRef.current) {
        previewTriggeredRef.current = false;
        void host.bridge.closeAttachmentPreview?.().catch(() => {});
      }
    };
  }, [activeMessageKey, host.bridge]);
  const openQuickRule = (preset: RuleEditorPreset) => {
    if (onOpenRuleEditor) onOpenRuleEditor(preset);
    else setLocalRulePreset(preset);
  };
  const handleToggleMute = async (targetRow: typeof row, muted: boolean) => {
    if (!targetRow || muting) return;
    setMuting(true);
    try {
      await toggleThreadMute(host, controller, targetRow, muted);
    } finally {
      setMuting(false);
    }
  };
  const currentMuted = Boolean(detail?.thread_muted ?? row?.thread_muted);
  const senderAddress = row ? addressOnly(row.sender) : "";
  const canMuteBridge = typeof host.bridge.setThreadMuted === "function";
  const canRulesBridge =
    typeof host.bridge.getInboxRules === "function" &&
    typeof host.bridge.setInboxRules === "function";
  const writable =
    s.snapshotPhase === "online" &&
    !compatBlocksWrites({ compat: s.snapshotCompat }) &&
    !s.busy;
  const hasRow = row !== null;
  const otpSubject = row?.subject ?? "";
  const otpBody = detail?.body || row?.snippet || "";
  const otp = useMemo(
    () => (hasRow ? detectOtpCode(otpSubject, otpBody) : null),
    [hasRow, otpSubject, otpBody],
  );
  const index = s.index;
  const navigationTotal = s.navigationTotal;
  const profile = row
    ? s.profiles.find((p) => p.id === row.account)
    : undefined;
  const inline =
    !!row && inlineCompose.inline && inlineCompose.source === sourceKey(row);
  const loadedComposer = inline ? unwrapComposeController(composer) : null;
  const menu = useContextMenu(),
    actions = useStudioActions(),
    menuDeps = useMailMenu(controller, composer, {
      toggleMute: canMuteBridge
        ? (targetRow, muted) => void handleToggleMute(targetRow, muted)
        : undefined,
      autoDeclutterSender: canRulesBridge
        ? (targetRow) =>
            openQuickRule(senderRulePreset(targetRow.sender, targetRow.account))
        : undefined,
    });
  const openTranslationSettings = () => {
    if (actions.openSettingsSection) {
      actions.openSettingsSection("maild.settings.translation");
      return;
    }
    host.openRole("settings");
  };
  const translateLabel = translateButtonTooltip(t);
  const displayMode =
    t.preference?.display_mode === "translated_only"
      ? "translated_only"
      : "bilingual";
  const showingTranslated =
    Boolean(translation?.available) &&
    t.phase === "translated" &&
    (body.mode === "html"
      ? Boolean(t.htmlResult && t.htmlResult.token === body.token)
      : Boolean(t.plainResult));
  const translatedSubject = showingTranslated
    ? ((body.mode === "html"
        ? t.htmlResult?.translated_subject
        : t.plainResult?.translated_subject) ?? null)
    : null;
  const originalSubject = row?.subject || m.studio_message_no_subject();
  return (
    <section className="reader-column" aria-label={m.studio_reader_label()}>
      <div className="reader-actions">
        <StudioTooltip
          label={m.studio_reader_back()}
          roleType="label"
          side="bottom"
        >
          <button
            className="icon-button back-button"
            aria-label={m.studio_reader_back()}
            onClick={() => controller.clearSelection()}
          >
            <Icon name="back" />
          </button>
        </StudioTooltip>
        <StudioTooltip
          label={m.studio_reader_archive()}
          roleType="description"
          side="bottom"
        >
          <button
            type="button"
            className="text-button reader-action-label"
            aria-label={m.studio_reader_archive()}
            disabled={!row || !writable}
            onClick={() => void controller.perform({ action: "archive" })}
          >
            <Icon name="archive" />
            <span>{m.studio_reader_archive()}</span>
          </button>
        </StudioTooltip>
        <StudioTooltip
          label={m.studio_reader_delete()}
          roleType="label"
          side="bottom"
        >
          <button
            className="icon-button danger-action"
            aria-label={m.studio_reader_delete()}
            disabled={!row || !writable}
            onClick={() => controller.requestAction("delete")}
          >
            <Icon name="trash" />
          </button>
        </StudioTooltip>
        <span className="toolbar-divider" />
        <StudioTooltip
          label={m.studio_reader_move_title()}
          roleType="description"
          side="bottom"
        >
          <button
            type="button"
            className="text-button reader-action-label"
            aria-label={m.studio_reader_move_title()}
            disabled={!row || !writable}
            onClick={() => controller.requestAction("move")}
          >
            <Icon name="folder" />
            <span>{m.studio_reader_move()}</span>
          </button>
        </StudioTooltip>
        <StudioTooltip
          label={m.studio_reader_toggle_star()}
          roleType="label"
          side="bottom"
        >
          <button
            className={`icon-button ${row?.flagged ? "starred" : ""}`}
            aria-label={m.studio_reader_toggle_star()}
            aria-pressed={row?.flagged ?? false}
            disabled={!row || !writable}
            onClick={() => void controller.toggleSelected("flagged")}
          >
            <Icon name="star" />
          </button>
        </StudioTooltip>
        {translation?.available && (
          <StudioTooltip
            label={translateLabel}
            shortcut={STUDIO_SHORTCUT_KEYS.translateMessage}
            roleType="label"
            side="bottom"
          >
            <button
              type="button"
              className={`icon-button translate-button${t.phase === "translated" ? " active" : ""}${t.phase === "translating" ? " translating" : ""}`}
              aria-label={translateLabel}
              aria-pressed={t.phase === "translated"}
              aria-busy={t.phase === "translating" || undefined}
              aria-keyshortcuts={formatAriaKeyShortcuts(
                STUDIO_SHORTCUT_KEYS.translateMessage,
              )}
              disabled={!row || !detail}
              onClick={() =>
                void translation.toggleTranslate(openTranslationSettings)
              }
            >
              <Icon name="translate" />
            </button>
          </StudioTooltip>
        )}
        <ReaderMoreMenu
          key={row ? messageKey(row) : "empty"}
          seen={row?.seen}
          threadOpen={s.threadOpen}
          threadMuted={currentMuted}
          canToggleSeen={!!row && writable}
          canOpenThread={!!row && s.snapshotPhase === "online"}
          canToggleMute={!!row && writable && canMuteBridge && !muting}
          canAutoArchiveSender={!!row && writable && canRulesBridge && !!senderAddress}
          onToggleSeen={() => void controller.toggleSelected("seen")}
          onOpenThread={() => void controller.openThread()}
          onToggleMute={
            canMuteBridge && row
              ? () => void handleToggleMute(row, !currentMuted)
              : undefined
          }
          onAutoArchiveSender={
            canRulesBridge && row && senderAddress
              ? () => openQuickRule(senderRulePreset(row.sender, row.account))
              : undefined
          }
        />
        <span className="spacer" />
        {dark && row && body.mode === "html" && (
          <StudioTooltip
            label={
              originalColors
                ? m.studio_reader_theme_dark_title()
                : m.studio_reader_theme_original_title()
            }
            roleType="description"
            side="bottom"
          >
            <button
              type="button"
              className="text-button reading-theme"
              onClick={() =>
                setOriginalFor(originalColors ? null : messageKey(row))
              }
            >
              {originalColors
                ? m.studio_reader_theme_dark()
                : m.studio_reader_theme_original()}
            </button>
          </StudioTooltip>
        )}
        <span className="reader-position">
          {index >= 0
            ? `${index + 1} / ${navigationTotal}`
            : row
              ? m.studio_reader_position_thread()
              : ""}
        </span>
        <StudioTooltip
          label={m.studio_reader_previous()}
          shortcut={STUDIO_SHORTCUT_KEYS.previousMessage}
          roleType="label"
          side="bottom"
        >
          <button
            className="icon-button previous-mail"
            aria-label={m.studio_reader_previous()}
            disabled={!row || index <= 0}
            onClick={() => controller.step(-1)}
          >
            <Icon name="back" />
          </button>
        </StudioTooltip>
        <StudioTooltip
          label={m.studio_reader_next()}
          shortcut={STUDIO_SHORTCUT_KEYS.nextMessage}
          roleType="label"
          side="bottom"
        >
          <button
            className="icon-button next-mail"
            aria-label={m.studio_reader_next()}
            disabled={!s.canStepNext}
            onClick={() => controller.step(1)}
          >
            <Icon name="back" />
          </button>
        </StudioTooltip>
      </div>
      {!row ? (
        <div className="reader-empty">
          <Icon name="mail" />
          <h2>{m.studio_reader_empty_title()}</h2>
          <p>{m.studio_reader_empty_hint()}</p>
          <div className="empty-shortcuts">
            <span>
              <ShortcutKeys
                shortcut={STUDIO_SHORTCUT_KEYS.composeNew}
                variant="inline"
              />{" "}
              {m.studio_reader_shortcut_compose()}
            </span>
            <span>
              <ShortcutKeys
                shortcut={STUDIO_SHORTCUT_KEYS.openPalette}
                variant="inline"
              />{" "}
              {m.studio_reader_shortcut_palette()}
            </span>
            <span>
              <ShortcutKeys
                shortcut={STUDIO_SHORTCUT_KEYS.focusSearch}
                variant="inline"
              />{" "}
              {m.studio_reader_shortcut_search()}
            </span>
            {actions.openShortcuts && (
              <button
                type="button"
                className="empty-shortcuts-button"
                onClick={() => actions.openShortcuts?.()}
              >
                <ShortcutKeys
                  shortcut={STUDIO_SHORTCUT_KEYS.openShortcuts}
                  variant="inline"
                />
                <span>{m.studio_reader_shortcut_help()}</span>
              </button>
            )}
          </div>
        </div>
      ) : (
        <div className="letter-scroll">
          <div
            className="letter-content"
            onContextMenu={(e) => {
              // The reply area holds the editor and its own controls.
              if ((e.target as Element).closest(".reply-section")) return;
              menu.offer(e, () => messageMenu(row, menuDeps, true), null);
            }}
          >
            <div className="letter-view" key={messageKey(row)}>
            <header className="letter-heading">
              {detail && (
                <MutedThreadBanner
                  detail={detail}
                  writable={writable && canMuteBridge}
                  busy={muting}
                  onUnmute={() => void handleToggleMute(row, false)}
                />
              )}
              <h2>
                {showingTranslated &&
                displayMode === "translated_only" &&
                translatedSubject
                  ? translatedSubject
                  : originalSubject}
              </h2>
              {showingTranslated &&
                displayMode === "bilingual" &&
                translatedSubject && (
                  <p className="letter-subject-translation">
                    {translatedSubject}
                  </p>
                )}
              <div className="letter-sender">
                <div
                  onContextMenu={(e) =>
                    menu.offer(e, () =>
                      addressMenu(
                        row.sender,
                        {
                          compose: (address) => void composer.create(address),
                          copy: actions.copy,
                          findSender: (address) => actions.search(address, true),
                          autoArchiveSender: canRulesBridge
                            ? (address) =>
                                openQuickRule(
                                  senderRulePreset(address, row.account),
                                )
                            : undefined,
                        },
                        writable,
                      ),
                    )
                  }
                >
                  <strong>{displayName(row.sender) || row.sender}</strong>
                  <span className="sender-address">
                    {addressOnly(row.sender)}
                  </span>
                  <p>
                    {m.studio_reader_to({ recipient: row.recipient || "—" })}
                    {detail?.cc
                      ? ` · ${m.studio_reader_cc({ cc: detail.cc })}`
                      : ""}
                  </p>
                </div>
                <time>{fullDate(row.sort_at)}</time>
              </div>
              {otp && (
                <OtpBar code={otp} notify={(text) => host.notify(text)} />
              )}
              {s.detailError && (
                <div className="notice error" role="alert">
                  {s.detailError}
                </div>
              )}
              {d.error && (
                <div className="notice error" role="alert">
                  {d.error}
                </div>
              )}
              {detail && (
                <UnsubscribeBanner
                  host={host}
                  detail={detail}
                  writable={writable}
                  onOpenSheet={() => setUnsubscribeOpen(true)}
                  onArchived={() => void controller.refresh(false)}
                />
              )}
              {detail && (
                <RemoteBanner
                  host={host}
                  detail={detail}
                  state={d}
                  documents={documents}
                  onPolicyChanged={() => controller.reloadSelected()}
                />
              )}
              {detail &&
                translation &&
                t.available &&
                (t.phase !== "idle" || t.detection !== null) && (
                  <PreloadableTranslationBanner
                    state={t}
                    controller={translation}
                    openTranslationSettings={openTranslationSettings}
                  />
                )}
            </header>
            {s.loadingDetail || body.mode === "loading" ? (
              <div className="body-loading" role="status">
                {m.studio_reader_loading_body()}
              </div>
            ) : detail && body.mode === "html" ? (
              <iframe
                className="studio-mail-frame"
                key={body.token}
                src={
                  showingTranslated &&
                  t.htmlResult &&
                  t.htmlResult.token === body.token
                    ? translatedReadingDocumentUrl(
                        body.url,
                        t.htmlResult,
                        displayMode,
                        dark && !originalColors,
                      )
                    : readingDocumentUrl(body.url, dark && !originalColors)
                }
                sandbox=""
                referrerPolicy="no-referrer"
                title={m.studio_reader_frame_title()}
              />
            ) : (
              detail && (
                <>
                  {showingTranslated &&
                  t.plainResult &&
                  t.plainResult.blocks.length > 0 ? (
                    <div
                      className={`studio-letter studio-letter-translated ${displayMode === "translated_only" ? "translated-only" : "bilingual"}`}
                    >
                      {t.plainResult.blocks.map((block) => (
                        <div className="letter-plain-block" key={block.id}>
                          {displayMode === "bilingual" && (
                            <p className="letter-plain-original">
                              {block.original}
                            </p>
                          )}
                          <p className="letter-plain-translation">
                            {block.translated}
                          </p>
                        </div>
                      ))}
                    </div>
                  ) : (
                    <pre className="studio-letter">
                      {detail.body || m.studio_reader_body_empty()}
                    </pre>
                  )}
                  {body.mode === "text" && body.note && detail.has_html && (
                    <p className="body-note">{body.note}</p>
                  )}
                </>
              )
            )}
            {detail && (
              <AttachmentStrip
                bridge={host.bridge}
                detail={detail}
                notify={(text) => host.notify(text)}
                onPreviewTriggered={() => {
                  previewTriggeredRef.current = true;
                }}
              />
            )}
            {s.threadOpen && <Thread controller={controller} />}
            </div>
            <section className="reply-section" aria-label={m.studio_reader_reply_label()}>
              <p className="reply-identity">
                {m.studio_reader_reply_identity({
                  account: controller.label(row.account),
                  address: profile?.address || row.account,
                })}
              </p>
              {!inline && (
                <div className="reply-bar">
                  <button
                    className="primary-button"
                    disabled={!writable}
                    onPointerEnter={() => {
                      void preloadComposeRuntime();
                      void PreloadableEditor.preload();
                    }}
                    onFocus={() => {
                      void preloadComposeRuntime();
                      void PreloadableEditor.preload();
                    }}
                    onClick={() => void composer.reply(row, "reply")}
                  >
                    <Icon name="reply" />
                    {m.studio_reader_reply()}
                  </button>
                  <button
                    className="text-button"
                    disabled={!writable}
                    onPointerEnter={() => {
                      void preloadComposeRuntime();
                      void PreloadableEditor.preload();
                    }}
                    onFocus={() => {
                      void preloadComposeRuntime();
                      void PreloadableEditor.preload();
                    }}
                    onClick={() => void composer.reply(row, "reply_all")}
                  >
                    <Icon name="reply" />
                    {m.studio_reader_reply_all()}
                  </button>
                  <button
                    className="text-button"
                    disabled={!writable}
                    onPointerEnter={() => void preloadComposeRuntime()}
                    onFocus={() => void preloadComposeRuntime()}
                    onClick={() => void composer.reply(row, "forward")}
                  >
                    <Icon name="forward" />
                    {m.studio_reader_forward()}
                  </button>
                </div>
              )}
              {inline && loadedComposer && (
                <PreloadableEditor controller={loadedComposer} inline />
              )}
            </section>
          </div>
        </div>
      )}
      {unsubscribeOpen && detail && detail.unsubscribe && (
        <UnsubscribeSheet
          host={host}
          detail={detail}
          info={detail.unsubscribe}
          composer={composer}
          onUnsubscribed={() => controller.reloadSelected()}
          onClose={() => setUnsubscribeOpen(false)}
        />
      )}
      {!onOpenRuleEditor && localRulePreset && (
        <PreloadableRuleEditorDialog
          host={host}
          accounts={
            s.profiles.length > 0
              ? s.profiles.map((p) => ({
                  id: p.id,
                  label: controller.label(p.id),
                }))
              : s.accounts.map((a) => ({
                  id: a.account,
                  label: controller.label(a.account),
                }))
          }
          preset={localRulePreset}
          foldersByAccount={
            localRulePreset.account
              ? {
                  [localRulePreset.account]: controller.foldersOf(
                    localRulePreset.account,
                  ),
                }
              : undefined
          }
          onClose={() => setLocalRulePreset(null)}
        />
      )}
      {d.pendingLink && (
        <LinkSheet
          link={d.pendingLink}
          documents={documents}
          notify={(text) => host.notify(text)}
          compose={(address) => {
            documents.dismissLink();
            void composer.create(address);
          }}
        />
      )}
    </section>
  );
});
