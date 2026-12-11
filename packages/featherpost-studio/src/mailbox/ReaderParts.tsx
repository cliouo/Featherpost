import { m } from '@featherpost/i18n/messages';
import { useEffect, useRef, useState } from 'react';

import { StudioDialog } from '../app/Dialog';
import { Icon } from '../app/Icon';
import type {
  MailBridge,
  UiAttachment,
  UiBackfillPreview,
  UiInboxRule,
  UiLink,
  UiMessage,
  UiUnsubscribeInfo,
} from '../bridge/types';
import { BridgeError, bridgeErrorText, errorCode } from '../bridge/errors';
import type { ComposeController } from '../compose/controller';
import { canFallbackToBrowser, unsubscribeFailureMessage } from '../declutter';
import type { Host } from '../host/host';
import { useStore } from '../host/hooks';
import { useUiLocale } from '../i18n';
import { detectShortcutPlatform } from '../shortcuts';
import { addressOnly, humanSize, localIsoDate, plural } from './format';
import type { DocumentController, DocumentState } from './document';
import { messageKey } from './controller';
import { BRAND } from '../brand';
import { StudioTooltip } from '../ui';
import { languageTagLabel } from '../settings/translation';
import {
  resolveEffectiveTargetLanguage,
  shouldShowDetectionBanner,
  type TranslationController,
  type TranslationState,
} from './translationController';

/** 发件人地址的域名（信任「整个域」的选项用）。 */
export function senderDomain(sender: string): string | null {
  const address = addressOnly(sender);
  const at = address.lastIndexOf('@');
  return at > 0 && at < address.length - 1 ? address.slice(at + 1).toLowerCase() : null;
}

interface BannerProps {
  host: Host;
  detail: UiMessage;
  state: DocumentState;
  documents: DocumentController;
  onPolicyChanged: () => void;
}

/**
 * 远程内容横幅（ADR-0033 决策 5）：阻止时给「加载本封」（会话内）与「始终允许」（写回内核名单）；
 * 放行时写明依据并给「停止信任」。没有远程引用就没有横幅。
 */
export function RemoteBanner({ host, detail, state, documents, onPolicyChanged }: BannerProps) {
  useUiLocale();
  const [busy, setBusy] = useState(false);
  const doc = state.document;
  if (!doc || state.key !== messageKey(detail) || state.status !== 'ready' || doc.remote_refs === 0) return null;
  const address = addressOnly(detail.sender).toLowerCase();
  const domain = senderDomain(detail.sender);
  const reason = detail.remote_content.reason;

  const patch = async (change: { trust?: string[]; untrust?: string[] }) => {
    setBusy(true);
    try {
      await host.bridge.setReadingPolicy(change);
      onPolicyChanged();
    } catch (error) {
      host.notify(errorCode(error) === 'denied' ? m.mailbox_remote_policy_denied() : m.mailbox_remote_policy_failed());
    } finally {
      setBusy(false);
    }
  };

  if (doc.allow_remote) {
    let text = m.mailbox_remote_allowed_once();
    let action: { label: string; run: () => void } | null = null;
    if (reason === 'trusted_address') {
      text = m.mailbox_remote_allowed_address({ address });
      action = { label: m.mailbox_remote_untrust_address(), run: () => void patch({ untrust: [address] }) };
    } else if (reason === 'trusted_domain' && domain) {
      text = m.mailbox_remote_allowed_domain({ domain });
      action = { label: m.mailbox_remote_untrust_domain(), run: () => void patch({ untrust: [domain] }) };
    } else if (reason === 'allow_all') {
      text = m.mailbox_remote_allowed_all();
    }
    return (
      <div className="remote-banner allowed" role="status">
        <span>{text}</span>
        {action && (
          <button type="button" className="text-button" disabled={busy} onClick={action.run}>
            {action.label}
          </button>
        )}
      </div>
    );
  }

  return (
    <div className="remote-banner" role="status">
      <span>
        {plural(doc.remote_refs, { one: m.mailbox_remote_blocked_one, other: m.mailbox_remote_blocked_other })}
        {doc.cid_missing > 0 &&
          plural(doc.cid_missing, { one: m.mailbox_remote_cid_missing_one, other: m.mailbox_remote_cid_missing_other })}
      </span>
      <button type="button" className="text-button" disabled={busy} onClick={() => documents.allowOnce(detail)}>
        {m.mailbox_remote_allow_once()}
      </button>
      {address.includes('@') && (
        <StudioTooltip
          label={m.mailbox_remote_trust_address_title()}
          roleType="description"
          side="bottom"
        >
          <button type="button" className="text-button" disabled={busy} onClick={() => void patch({ trust: [address] })}>
            {m.mailbox_remote_trust_address({ address })}
          </button>
        </StudioTooltip>
      )}
    </div>
  );
}

interface TranslationBannerProps {
  state: TranslationState;
  controller: TranslationController;
  openTranslationSettings: () => void;
}

/**
 * Compact single-line translation banner in `.letter-heading` reusing `.remote-banner` visual
 * grammar (ADR-0050). Hidden completely when no provider is configured; never includes a
 * foreground display-mode dropdown.
 */
export function TranslationBanner({
  state,
  controller,
  openTranslationSettings,
}: TranslationBannerProps) {
  useUiLocale();
  if (!state.available) return null;

  if (state.phase === "translating") {
    const progress = state.progress;
    const text =
      progress && progress.totalBatches > 0
        ? m.studio_reader_translate_banner_progress({
            completed: progress.completedBatches,
            total: progress.totalBatches,
          })
        : m.studio_reader_translate_banner_progress_pending();
    return (
      <div
        className="remote-banner translation-banner translating"
        role="status"
        aria-label={m.studio_reader_translate_banner_label()}
      >
        <span>{text}</span>
        <button
          type="button"
          className="text-button"
          onClick={() => controller.cancel()}
        >
          {m.studio_reader_translate_cancel_short()}
        </button>
      </div>
    );
  }

  if (state.phase === "translated") {
    const activeResult = state.htmlResult ?? state.plainResult;
    if (!activeResult) return null;
    const rawSource = activeResult.source_lang?.trim() ?? "";
    const resolvedTarget = resolveEffectiveTargetLanguage(activeResult.target_lang);
    const targetLabel = languageTagLabel(resolvedTarget);
    const hasKnownSource =
      rawSource.length > 0 &&
      rawSource.toLowerCase() !== "unknown" &&
      rawSource.toLowerCase() !== "auto";
    const statusText = hasKnownSource
      ? m.studio_reader_translate_banner_translated({
          source: languageTagLabel(rawSource),
          target: targetLabel,
        })
      : m.studio_reader_translate_banner_translated_to({
          target: targetLabel,
        });
    return (
      <div
        className="remote-banner translation-banner translated"
        role="status"
        aria-label={m.studio_reader_translate_banner_label()}
      >
        <span>{statusText}</span>
        <button
          type="button"
          className="text-button"
          onClick={() => controller.showOriginal()}
        >
          {m.studio_reader_translate_original()}
        </button>
        <button
          type="button"
          className="text-button"
          onClick={() => void controller.retranslate(openTranslationSettings)}
        >
          {m.studio_reader_translate_retranslate()}
        </button>
      </div>
    );
  }

  if (state.phase === "error" && state.error) {
    return (
      <div
        className="remote-banner translation-banner error"
        role="alert"
        aria-label={m.studio_reader_translate_banner_label()}
      >
        <span>{state.error.message}</span>
        {state.error.action === "open_settings" ? (
          <button
            type="button"
            className="text-button"
            onClick={openTranslationSettings}
          >
            {m.studio_reader_translate_open_settings()}
          </button>
        ) : (
          <button
            type="button"
            className="text-button"
            onClick={() => void controller.translate(false, openTranslationSettings)}
          >
            {m.studio_reader_translate_retry()}
          </button>
        )}
        <StudioTooltip
          label={m.studio_reader_translate_banner_dismiss()}
          roleType="label"
          side="bottom"
        >
          <button
            type="button"
            className="translation-banner-dismiss"
            aria-label={m.studio_reader_translate_banner_dismiss()}
            onClick={() => controller.dismissBanner()}
          >
            ×
          </button>
        </StudioTooltip>
      </div>
    );
  }

  if (!shouldShowDetectionBanner(state) || !state.detection) {
    return null;
  }

  const detectedLabel = languageTagLabel(state.detection.language);
  return (
    <div
      className="remote-banner translation-banner detected"
      role="status"
      aria-label={m.studio_reader_translate_banner_label()}
    >
      <span>
        {m.studio_reader_translate_banner_detected({ language: detectedLabel })}
      </span>
      <button
        type="button"
        className="text-button translation-banner-primary"
        onClick={() => void controller.translate(false, openTranslationSettings)}
      >
        {m.studio_reader_translate_action()}
      </button>
      <button
        type="button"
        className="text-button"
        disabled={state.ignoringLanguage}
        onClick={() => void controller.ignoreDetectedLanguage()}
      >
        {m.studio_reader_translate_banner_never({ language: detectedLabel })}
      </button>
      <StudioTooltip
        label={m.studio_reader_translate_banner_dismiss()}
        roleType="label"
        side="bottom"
      >
        <button
          type="button"
          className="translation-banner-dismiss"
          aria-label={m.studio_reader_translate_banner_dismiss()}
          onClick={() => controller.dismissBanner()}
        >
          ×
        </button>
      </StudioTooltip>
    </div>
  );
}

interface StripProps {
  bridge: MailBridge;
  detail: UiMessage;
  notify: (text: string) => void;
  compose?: (address: string) => void;
  onPreviewTriggered?: () => void;
}

/** 附件条（决策 8 / P1-PR4）：只列非内联附件；`stored` 才有「保存」，macOS 上同时提供 Quick Look 预览与 Space 快捷键。 */
export function AttachmentStrip({ bridge, detail, notify, onPreviewTriggered }: StripProps) {
  useUiLocale();
  const [saving, setSaving] = useState<number | null>(null);
  const [previewing, setPreviewing] = useState<number | null>(null);
  const previewSeqRef = useRef(0);
  const visible = detail.attachments.filter((attachment) => !attachment.inline);
  if (visible.length === 0) return null;

  const isMacPlatform = detectShortcutPlatform() === 'mac';
  const hasPreviewBridge = isMacPlatform && typeof bridge.previewAttachment === 'function';

  const save = async (attachment: UiAttachment) => {
    setSaving(attachment.part_index);
    try {
      const path = await bridge.saveAttachment({ account: detail.account, folder: detail.folder, uid: detail.uid }, attachment.part_index);
      if (path) notify(m.mailbox_attachment_saved({ path }));
    } catch (error) {
      notify(errorCode(error) === 'not_found' ? m.mailbox_attachment_not_cached() : m.mailbox_attachment_save_failed());
    } finally {
      setSaving(null);
    }
  };

  const preview = async (attachment: UiAttachment) => {
    if (!bridge.previewAttachment) return;
    const seq = ++previewSeqRef.current;
    setPreviewing(attachment.part_index);
    onPreviewTriggered?.();
    try {
      await bridge.previewAttachment(
        { account: detail.account, folder: detail.folder, uid: detail.uid },
        attachment.part_index,
      );
    } catch (error) {
      if (previewSeqRef.current === seq) {
        notify(
          error instanceof BridgeError
            ? bridgeErrorText(error.detail)
            : m.mailbox_attachment_preview_failed(),
        );
      }
    } finally {
      if (previewSeqRef.current === seq) {
        setPreviewing(null);
      }
    }
  };

  return (
    <div className="attachment-strip" aria-label={m.mailbox_attachment_strip_label()}>
      {visible.map((attachment) => {
        const displayTitle = attachment.filename || m.mailbox_attachment_untitled({ index: attachment.part_index });
        const canPreview = attachment.stored && hasPreviewBridge;
        const isPreviewing = previewing === attachment.part_index;
        return (
          <div
            key={attachment.part_index}
            className="attachment"
            role="group"
            tabIndex={0}
            aria-label={displayTitle}
            onKeyDown={(event) => {
              if (!canPreview) return;
              if (event.key !== ' ' && event.code !== 'Space') return;
              if (event.nativeEvent.isComposing || event.keyCode === 229) return;
              if (event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
              const target = event.target as HTMLElement | null;
              if (target && target.closest('button')) return;
              event.preventDefault();
              void preview(attachment);
            }}
          >
            <span className="file-icon" aria-hidden="true">{(attachment.mime_type.split('/')[1] ?? 'file').slice(0, 4).toUpperCase()}</span>
            <span className="attachment-copy">
              <strong>{displayTitle}</strong>
              <small>
                {humanSize(attachment.size)}
                {attachment.stored ? '' : ` · ${m.mailbox_attachment_not_stored()}`}
              </small>
            </span>
            {attachment.stored && (
              <span className="attachment-actions">
                {canPreview && (
                  <StudioTooltip
                    label={isPreviewing ? m.mailbox_attachment_previewing() : m.mailbox_attachment_preview()}
                    shortcut="space"
                    roleType="label"
                    side="top"
                  >
                    <button
                      type="button"
                      className="icon-button attachment-preview-button"
                      aria-label={isPreviewing ? m.mailbox_attachment_previewing() : m.mailbox_attachment_preview()}
                      aria-busy={isPreviewing || undefined}
                      onClick={() => void preview(attachment)}
                    >
                      <Icon name="eye" />
                    </button>
                  </StudioTooltip>
                )}
                <button type="button" className="text-button" disabled={saving !== null} onClick={() => void save(attachment)}>
                  {saving === attachment.part_index ? m.mailbox_attachment_saving() : m.mailbox_attachment_save()}
                </button>
              </span>
            )}
          </div>
        );
      })}
    </div>
  );
}

interface SheetProps {
  link: UiLink;
  documents: DocumentController;
  notify: (text: string) => void;
  compose?: (address: string) => void;
}

async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

/** 阅读区顶部的验证码条：一键复制，短暂显示「已复制」。 */
export function OtpBar({ code, notify }: { code: string; notify: (text: string) => void }) {
  useUiLocale();
  const [copied, setCopied] = useState(false);
  useEffect(() => setCopied(false), [code]);
  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1600);
    return () => clearTimeout(timer);
  }, [copied]);
  return (
    <div className="otp-bar" role="group" aria-label={m.mailbox_otp_label()}>
      <span className="otp-label">{m.mailbox_otp_label()}</span>
      <code className="otp-code">{code}</code>
      <button
        type="button"
        className="otp-copy"
        aria-live="polite"
        onClick={() =>
          void copyText(code).then((ok) => {
            if (ok) setCopied(true);
            else notify(m.mailbox_clipboard_unavailable());
          })
        }
      >
        {copied ? m.mailbox_otp_copied() : m.mailbox_otp_copy()}
      </button>
    </div>
  );
}

/** 链接确认面板（决策 6）：先看见真实目标，再决定。 */
export function LinkSheet({ link, documents, notify, compose }: SheetProps) {
  useUiLocale();
  const cancelRef = useRef<HTMLButtonElement>(null);

  const web = link.kind === 'http' || link.kind === 'https';
  const copy = async (text: string, copied: () => string) => {
    notify((await copyText(text)) ? copied() : m.mailbox_clipboard_unavailable());
  };
  const title = web ? m.mailbox_link_title_web() : link.kind === 'mailto' ? m.mailbox_link_title_mailto() : m.mailbox_link_title_other();
  const scheme = link.href.split(':')[0]?.toLowerCase() ?? '';
  const lead = web ? (
    <>
      {m.mailbox_link_web_lead()}<span className="link-host">{link.host || m.mailbox_link_unknown_host()}</span>
      {link.kind === 'http' && <span className="tag warn">{m.mailbox_link_http_tag()}</span>}
    </>
  ) : link.kind === 'mailto' ? (
    m.mailbox_link_mailto_lead()
  ) : (
    <>
      {m.mailbox_link_other_lead_before()}<code>{scheme || link.host}</code>{m.mailbox_link_other_lead_after()}
      {m.mailbox_link_other_policy({ product: BRAND.productName })}
    </>
  );

  return (
    <StudioDialog
      variant="sheet"
      role="dialog"
      title={title}
      description={lead}
      descriptionClassName="sheet-lead"
      dismissOnOutsideClick
      showCloseButton={false}
      initialFocusRef={cancelRef}
      onClose={() => documents.dismissLink()}
    >
      <code className="link-target" aria-label={m.mailbox_link_target_label()}>{link.href}</code>
      <div className="sheet-actions">
        <button ref={cancelRef} type="button" className="text-button" onClick={() => documents.dismissLink()}>
          {web ? m.mailbox_action_cancel() : m.mailbox_dialog_close()}
        </button>
        <button type="button" className="text-button" onClick={() => void copy(link.kind === 'mailto' ? link.host || link.href : link.href, link.kind === 'mailto' ? m.mailbox_link_copied_address : m.mailbox_link_copied_link)}>
          {link.kind === 'mailto' ? m.mailbox_link_copy_address() : m.mailbox_link_copy_link()}
        </button>
        {link.kind === 'mailto' && compose && <button type="button" className="primary-button" onClick={()=>{try { const address=decodeURIComponent(link.href.slice(7).split('?')[0]!); compose(address); } catch { notify(m.mailbox_link_mailto_invalid()); }}}>{m.mailbox_link_compose()}</button>}
        {web && (
          <button
            type="button"
            className="primary-button"
            onClick={() => void documents.openPendingLink().then((ok) => { if (!ok) notify(m.mailbox_link_open_failed()); })}
          >
            {m.mailbox_link_open()}
          </button>
        )}
      </div>
    </StudioDialog>
  );
}

/** 静音会话横幅（ADR-0052）：仅在 `detail.thread_muted === true` 时显示。 */
export function MutedThreadBanner({
  detail,
  writable,
  busy = false,
  onUnmute,
}: {
  detail: UiMessage;
  writable: boolean;
  busy?: boolean;
  onUnmute: () => void;
}) {
  useUiLocale();
  if (!detail.thread_muted) return null;
  return (
    <div className="remote-banner muted-thread-banner" role="status">
      <Icon name="bell-off" />
      <span>{m.mailbox_mute_banner()}</span>
      <button
        type="button"
        className="text-button"
        disabled={!writable || busy}
        onClick={onUnmute}
      >
        {m.mailbox_mute_unmute()}
      </button>
    </div>
  );
}

/**
 * 退订横幅（v0.6 P3）：复用 `.remote-banner` 平静语法，仅在 `detail.unsubscribe != null` 时显示。
 * 已退订时展示日期并提供轻量的「归档此发件人旧信」确认入口。
 */
export function UnsubscribeBanner({
  host,
  detail,
  writable,
  onOpenSheet,
  onArchived,
}: {
  host: Host;
  detail: UiMessage;
  writable: boolean;
  onOpenSheet: () => void;
  onArchived?: () => void;
}) {
  useUiLocale();
  const info = detail.unsubscribe;
  const [previewBusy, setPreviewBusy] = useState(false);
  const [applyingArchive, setApplyingArchive] = useState(false);
  const [archiveConfirm, setArchiveConfirm] = useState<{
    rule: UiInboxRule;
    preview: UiBackfillPreview;
    sender: string;
  } | null>(null);
  const cancelArchiveRef = useRef<HTMLButtonElement>(null);

  if (!info) return null;

  const senderAddress = addressOnly(detail.sender).toLowerCase();
  const canArchiveOld =
    writable &&
    senderAddress.includes('@') &&
    typeof host.bridge.previewInboxRuleBackfill === 'function' &&
    typeof host.bridge.applyInboxRuleBackfill === 'function';

  const startArchiveOld = async () => {
    if (!canArchiveOld || previewBusy) return;
    const rule: UiInboxRule = {
      id: 'unsub_archive_sender',
      enabled: true,
      account: detail.account,
      match_kind: 'sender',
      pattern: senderAddress,
      action: { type: 'archive' },
    };
    setPreviewBusy(true);
    try {
      const preview = await host.bridge.previewInboxRuleBackfill!(rule);
      if (preview.matched === 0) {
        host.notify(m.mailbox_unsubscribe_archive_none());
        return;
      }
      setArchiveConfirm({ rule, preview, sender: senderAddress });
    } catch (error) {
      host.notify(
        error instanceof BridgeError
          ? bridgeErrorText(error.detail)
          : m.mailbox_unsubscribe_archive_failed(),
      );
    } finally {
      setPreviewBusy(false);
    }
  };

  const confirmArchiveOld = async () => {
    if (!archiveConfirm || applyingArchive || !host.bridge.applyInboxRuleBackfill) return;
    setApplyingArchive(true);
    try {
      const result = await host.bridge.applyInboxRuleBackfill(archiveConfirm.rule);
      if (result.archive_unavailable) {
        host.notify(m.mailbox_unsubscribe_archive_unavailable());
      } else if (result.queued > 0 && result.remaining > 0) {
        host.notify(
          m.mailbox_unsubscribe_archive_done_remaining({
            queued: result.queued,
            remaining: result.remaining,
          }),
        );
      } else if (result.queued > 0) {
        host.notify(m.mailbox_unsubscribe_archive_done({ queued: result.queued }));
      } else {
        host.notify(m.mailbox_unsubscribe_archive_none());
      }
      setArchiveConfirm(null);
      onArchived?.();
    } catch (error) {
      host.notify(
        error instanceof BridgeError
          ? bridgeErrorText(error.detail)
          : m.mailbox_unsubscribe_archive_failed(),
      );
    } finally {
      setApplyingArchive(false);
    }
  };

  if (info.unsubscribed_at != null) {
    const date = localIsoDate(info.unsubscribed_at) || '—';
    return (
      <>
        <div
          className="remote-banner unsubscribe-banner done"
          role="status"
          aria-label={m.mailbox_unsubscribe_banner_label()}
        >
          <span>{m.mailbox_unsubscribe_banner_done({ date })}</span>
          {canArchiveOld && (
            <button
              type="button"
              className="text-button"
              disabled={previewBusy || applyingArchive}
              onClick={() => void startArchiveOld()}
            >
              {m.mailbox_unsubscribe_archive_old()}
            </button>
          )}
        </div>
        {archiveConfirm && (
          <StudioDialog
            variant="sheet"
            role="dialog"
            title={m.mailbox_unsubscribe_archive_confirm_title()}
            description={
              archiveConfirm.preview.truncated
                ? m.mailbox_unsubscribe_archive_confirm_truncated({
                    count: archiveConfirm.preview.matched,
                    sender: archiveConfirm.sender,
                    cap: archiveConfirm.preview.cap,
                  })
                : plural(archiveConfirm.preview.matched, {
                    one: ({ count }) =>
                      m.mailbox_unsubscribe_archive_confirm_body_one({
                        count,
                        sender: archiveConfirm.sender,
                      }),
                    other: ({ count }) =>
                      m.mailbox_unsubscribe_archive_confirm_body_other({
                        count,
                        sender: archiveConfirm.sender,
                      }),
                  })
            }
            descriptionClassName="sheet-lead"
            busy={applyingArchive}
            dismissOnOutsideClick
            showCloseButton={false}
            initialFocusRef={cancelArchiveRef}
            onClose={() => setArchiveConfirm(null)}
          >
            <div className="sheet-actions">
              <button
                ref={cancelArchiveRef}
                type="button"
                className="text-button"
                disabled={applyingArchive}
                onClick={() => setArchiveConfirm(null)}
              >
                {m.mailbox_action_cancel()}
              </button>
              <button
                type="button"
                className="primary-button"
                disabled={applyingArchive}
                onClick={() => void confirmArchiveOld()}
              >
                {m.mailbox_unsubscribe_archive_confirm_action()}
              </button>
            </div>
          </StudioDialog>
        )}
      </>
    );
  }

  const senderHintDate =
    info.sender_unsubscribed_at != null ? localIsoDate(info.sender_unsubscribed_at) : '';

  return (
    <div
      className="remote-banner unsubscribe-banner"
      role="status"
      aria-label={m.mailbox_unsubscribe_banner_label()}
    >
      <span>
        {m.mailbox_unsubscribe_banner_host({ host: info.target_host })}
        {senderHintDate ? (
          <span className="unsubscribe-sender-hint">
            {' · '}
            {m.mailbox_unsubscribe_banner_sender_hint({ date: senderHintDate })}
          </span>
        ) : null}
      </span>
      <button
        type="button"
        className="text-button"
        disabled={!writable}
        onClick={onOpenSheet}
      >
        {m.mailbox_unsubscribe_action()}
      </button>
    </div>
  );
}

/**
 * 退订确认抽屉（v0.6 P3）：支持 `one_click`（含失败内联浏览器降级）、`https` 与 `mailto`
 * （含仅收信账户降级为复制/改用其他账户起草）。默认焦点始终落在「取消」按钮。
 */
export function UnsubscribeSheet({
  host,
  detail,
  info,
  composer,
  onUnsubscribed,
  onClose,
}: {
  host: Host;
  detail: UiMessage;
  info: UiUnsubscribeInfo;
  composer: ComposeController;
  onUnsubscribed: () => void;
  onClose: () => void;
}) {
  useUiLocale();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const [busy, setBusy] = useState(false);
  const [errorText, setErrorText] = useState<string | null>(null);
  const [browserFallbackUrl, setBrowserFallbackUrl] = useState<string | null>(null);

  const senders = useStore(composer.store, (c) => c.senders);
  const composeOnline = useStore(composer.store, (c) => c.online);

  useEffect(() => {
    if (info.kind === 'mailto' && senders.length === 0 && composeOnline) {
      void composer.refresh();
    }
  }, [composer, composeOnline, info.kind, senders.length]);

  const identity = {
    account: detail.account,
    folder: detail.folder,
    uid: detail.uid,
  };

  const openUrlAndRecordManual = async (url: string) => {
    if (!host.bridge.openExternalUrl) {
      host.notify(m.mailbox_unsubscribe_https_open_failed());
      return;
    }
    setBusy(true);
    setErrorText(null);
    try {
      await host.bridge.openExternalUrl(url);
      if (host.bridge.unsubscribeMessage) {
        try {
          await host.bridge.unsubscribeMessage(identity, { recordManual: true });
        } catch {
          // Best-effort manual recording after browser opens.
        }
      }
      host.notify(m.mailbox_unsubscribe_https_opened());
      onUnsubscribed();
      onClose();
    } catch {
      setErrorText(m.mailbox_unsubscribe_https_open_failed());
      host.notify(m.mailbox_unsubscribe_https_open_failed());
    } finally {
      setBusy(false);
    }
  };

  const runOneClick = async () => {
    if (!host.bridge.unsubscribeMessage || busy) return;
    setBusy(true);
    setErrorText(null);
    setBrowserFallbackUrl(null);
    try {
      const result = await host.bridge.unsubscribeMessage(identity);
      if (result.ok) {
        host.notify(m.mailbox_unsubscribe_one_click_success());
        onUnsubscribed();
        onClose();
        return;
      }
      setErrorText(unsubscribeFailureMessage(result));
      if (canFallbackToBrowser(result, info.url)) {
        setBrowserFallbackUrl(info.url ?? null);
      }
    } catch (error) {
      setErrorText(
        error instanceof BridgeError
          ? bridgeErrorText(error.detail)
          : m.mailbox_unsubscribe_reason_generic(),
      );
    } finally {
      setBusy(false);
    }
  };

  const draftMailto = async (account: string) => {
    const mailto = info.mailto;
    if (!mailto || busy) return;
    setBusy(true);
    setErrorText(null);
    try {
      const created = await composer.createPrefilled({
        account,
        to: mailto.to,
        subject: mailto.subject ?? '',
        body: mailto.body ?? '',
      });
      if (created) {
        if (host.bridge.unsubscribeMessage) {
          try {
            await host.bridge.unsubscribeMessage(identity, { recordManual: true });
          } catch {
            // Best-effort manual recording after creating draft.
          }
        }
        onUnsubscribed();
        onClose();
      }
    } finally {
      setBusy(false);
    }
  };

  const copyMailtoSummary = async () => {
    const mailto = info.mailto;
    if (!mailto) return;
    const parts = [mailto.to];
    if (mailto.subject) parts.push(`${m.mailbox_unsubscribe_mailto_subject()}: ${mailto.subject}`);
    if (mailto.body) parts.push(mailto.body);
    const ok = await copyText(parts.join('\n'));
    host.notify(ok ? m.mailbox_unsubscribe_mailto_copied() : m.mailbox_clipboard_unavailable());
  };

  const accountSender = senders.find((s) => s.account === detail.account && s.available);
  const otherSender = senders.find((s) => s.account !== detail.account && s.available);

  const lead =
    info.kind === 'one_click'
      ? m.mailbox_unsubscribe_one_click_lead({ host: info.target_host })
      : info.kind === 'https'
        ? m.mailbox_unsubscribe_https_lead({ host: info.target_host })
        : m.mailbox_unsubscribe_mailto_lead();

  return (
    <StudioDialog
      variant="sheet"
      role="dialog"
      title={m.mailbox_unsubscribe_sheet_title()}
      description={lead}
      descriptionClassName="sheet-lead"
      busy={busy}
      dismissOnOutsideClick
      showCloseButton={false}
      initialFocusRef={cancelRef}
      onClose={onClose}
    >
      {(info.kind === 'one_click' || info.kind === 'https') && info.url && (
        <code className="link-target" aria-label={m.mailbox_link_target_label()}>
          {info.url}
        </code>
      )}
      {info.kind === 'mailto' && info.mailto && (
        <div className="unsubscribe-mailto-card">
          <div>
            <strong>{m.mailbox_unsubscribe_mailto_to()}</strong>
            <code>{info.mailto.to}</code>
          </div>
          {info.mailto.subject && (
            <div>
              <strong>{m.mailbox_unsubscribe_mailto_subject()}</strong>
              <span>{info.mailto.subject}</span>
            </div>
          )}
          {info.mailto.body && (
            <div>
              <strong>{m.mailbox_unsubscribe_mailto_body()}</strong>
              <span>{info.mailto.body}</span>
            </div>
          )}
        </div>
      )}
      {info.kind === 'mailto' && !accountSender && (
        <div className="notice unsubscribe-notice" role="status">
          {m.mailbox_unsubscribe_mailto_receive_only()}
        </div>
      )}
      {errorText && (
        <div className="notice error unsubscribe-notice" role="alert">
          {errorText}
        </div>
      )}
      <div className="sheet-actions">
        <button
          ref={cancelRef}
          type="button"
          className="text-button"
          disabled={busy}
          onClick={onClose}
        >
          {m.mailbox_action_cancel()}
        </button>

        {info.kind === 'one_click' && (
          <>
            {browserFallbackUrl && (
              <button
                type="button"
                className="primary-button"
                disabled={busy}
                onClick={() => void openUrlAndRecordManual(browserFallbackUrl)}
              >
                {m.mailbox_unsubscribe_fallback_browser()}
              </button>
            )}
            {!browserFallbackUrl && (
              <button
                type="button"
                className="primary-button"
                disabled={busy}
                onClick={() => void runOneClick()}
              >
                {busy
                  ? m.mailbox_unsubscribe_one_click_submitting()
                  : m.mailbox_unsubscribe_one_click_confirm()}
              </button>
            )}
          </>
        )}

        {info.kind === 'https' && info.url && (
          <>
            <button
              type="button"
              className="text-button"
              disabled={busy}
              onClick={() =>
                void copyText(info.url!).then((ok) =>
                  host.notify(ok ? m.mailbox_link_copied_link() : m.mailbox_clipboard_unavailable()),
                )
              }
            >
              {m.mailbox_link_copy_link()}
            </button>
            <button
              type="button"
              className="primary-button"
              disabled={busy}
              onClick={() => void openUrlAndRecordManual(info.url!)}
            >
              {m.mailbox_unsubscribe_https_confirm()}
            </button>
          </>
        )}

        {info.kind === 'mailto' && info.mailto && accountSender && (
          <>
            <button
              type="button"
              className="text-button"
              disabled={busy}
              onClick={() => void copyMailtoSummary()}
            >
              {m.mailbox_unsubscribe_mailto_copy()}
            </button>
            <button
              type="button"
              className="primary-button"
              disabled={busy}
              onClick={() => void draftMailto(detail.account)}
            >
              {m.mailbox_unsubscribe_mailto_confirm()}
            </button>
          </>
        )}

        {info.kind === 'mailto' && info.mailto && !accountSender && (
          <>
            {otherSender && (
              <button
                type="button"
                className="text-button"
                disabled={busy}
                onClick={() => void draftMailto(otherSender.account)}
              >
                {m.mailbox_unsubscribe_mailto_use_other()}
              </button>
            )}
            <button
              type="button"
              className="primary-button"
              disabled={busy}
              onClick={() => void copyMailtoSummary()}
            >
              {m.mailbox_unsubscribe_mailto_copy()}
            </button>
          </>
        )}
      </div>
    </StudioDialog>
  );
}
