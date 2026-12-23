import { m } from "@featherpost/i18n/messages";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type RefObject,
} from "react";

import { Icon } from "../app/Icon";
import { compatBlocksWrites, type UiSummary } from "../bridge/types";
import { useStore } from "../host/hooks";
import { folderLabel, useUiLocale } from "../i18n";
import { Choice } from "../settings/Choice";
import {
  StudioDropdownMenu,
  StudioDropdownMenuItem,
  StudioDropdownMenuMeta,
  StudioDropdownMenuSeparator,
} from "../ui/Menu";
import { StudioTooltip } from "../ui/Tooltip";
import { Dialog } from "./Dialog";
import { messageKey, type MailboxController } from "./controller";
import { plural } from "./format";

export const BATCH_PILL_NARROW_WIDTH = 340;

const useIsoLayoutEffect =
  typeof window !== "undefined" ? useLayoutEffect : useEffect;

/**
 * Top-level overlays for batch reports and Move/Delete confirmation dialogs.
 * Kept at `.mail-view` level so reading-pane, context-menu, and command-palette
 * actions continue to work even when `checked.length === 0`.
 */
export function BatchOverlays({
  controller,
  openActivity,
}: {
  controller: MailboxController;
  openActivity: () => void;
}) {
  useUiLocale();
  const s = useStore(controller.store);
  const prompt = s.prompt;
  const [target, setTarget] = useState("");
  const frozen = prompt?.rows ?? [];
  const account = frozen[0]?.account ?? "";
  const targets = controller
    .foldersOf(account)
    .filter((f) => f.present && !frozen.some((r) => r.folder === f.name));
  const writesBlocked = compatBlocksWrites(s.snapshot);

  return (
    <>
      {s.report && (
        <div
          className={`batch-report${s.report.unconfirmed ? " warn" : ""}`}
          role="status"
        >
          <span>
            {plural(s.report.queued, {
              one: m.mailbox_batch_report_queued_one,
              other: m.mailbox_batch_report_queued_other,
            })}
            {s.report.unchanged
              ? m.mailbox_batch_report_unchanged({ count: s.report.unchanged })
              : ""}
            {s.report.unconfirmed
              ? m.mailbox_batch_report_unconfirmed({
                  count: s.report.unconfirmed,
                })
              : ""}
            {m.mailbox_batch_report_end()}
            {s.report.error || m.mailbox_batch_report_hint()}
          </span>
          <button className="text-button" onClick={openActivity}>
            {m.mailbox_activity_title()}
          </button>
          <button
            className="text-button"
            onClick={() => controller.dismissReport()}
          >
            {m.mailbox_dialog_close()}
          </button>
        </div>
      )}
      {prompt && (
        <Dialog
          title={
            prompt.kind === "delete"
              ? plural(frozen.length, {
                  one: m.mailbox_batch_delete_title_one,
                  other: m.mailbox_batch_delete_title_other,
                })
              : plural(frozen.length, {
                  one: m.mailbox_batch_move_title_one,
                  other: m.mailbox_batch_move_title_other,
                })
          }
          busy={s.busy}
          onClose={() => controller.closePrompt()}
        >
          <ul className="action-message-list">
            {frozen.map((r) => (
              <li key={JSON.stringify([r.account, r.folder, r.uid])}>
                <strong>{r.subject || m.mailbox_subject_empty()}</strong>
                <span>
                  {controller.label(r.account)} · {r.folder} · {r.sender}
                </span>
              </li>
            ))}
          </ul>
          {prompt.kind === "delete" ? (
            <div className="delete-policies">
              {[
                ...new Map(
                  frozen.map((r) => [
                    JSON.stringify([r.account, r.folder]),
                    r,
                  ]),
                ).values(),
              ].map((r) => {
                const trash = controller
                  .foldersOf(r.account)
                  .find((f) => f.role === "trash");
                return (
                  <p key={JSON.stringify([r.account, r.folder])}>
                    {m.mailbox_delete_policy_scope({
                      account: controller.label(r.account),
                      folder: r.folder,
                    })}
                    {trash && trash.name !== r.folder
                      ? m.mailbox_delete_policy_trash({
                          folder: folderLabel(trash),
                        })
                      : m.mailbox_delete_policy_flag()}
                  </p>
                );
              })}
              <p className="group-note">{m.mailbox_delete_policy_note()}</p>
            </div>
          ) : (
            <label className="move-target">
              {m.mailbox_move_target()}
              <Choice
                aria-label={m.mailbox_move_target()}
                value={targets.some((f) => f.name === target) ? target : ""}
                onValueChange={setTarget}
              >
                <option value="">{m.mailbox_move_target_placeholder()}</option>
                {targets.map((f) => (
                  <option key={f.name} value={f.name}>
                    {folderLabel(f)}
                  </option>
                ))}
              </Choice>
              {targets.length === 0 && (
                <span>{m.mailbox_move_target_empty()}</span>
              )}
            </label>
          )}
          <footer>
            <button
              className="text-button"
              disabled={s.busy}
              onClick={() => controller.closePrompt()}
            >
              {m.mailbox_action_cancel()}
            </button>
            <button
              className={
                prompt.kind === "delete"
                  ? "primary-button danger-button"
                  : "primary-button"
              }
              disabled={
                s.busy ||
                s.snapshot.phase !== "online" ||
                writesBlocked ||
                (prompt.kind === "move" &&
                  !targets.some((f) => f.name === target))
              }
              onClick={async () => {
                await controller.perform(
                  prompt.kind === "delete"
                    ? { action: "delete" }
                    : { action: "move", target },
                  frozen,
                );
                controller.closePrompt();
              }}
            >
              {s.busy
                ? m.mailbox_activity_submitting()
                : prompt.kind === "delete"
                  ? m.mailbox_batch_delete_confirm()
                  : m.mailbox_batch_move_confirm()}
            </button>
          </footer>
        </Dialog>
      )}
    </>
  );
}

/**
 * Compact bottom floating batch action pill scoped strictly to `.message-column > .message-list-stage`.
 */
export function BatchActionPill({
  controller,
  stageRef,
  restoreFocus,
}: {
  controller: MailboxController;
  stageRef?: RefObject<HTMLElement | null>;
  restoreFocus?: () => void;
}) {
  useUiLocale();
  const s = useStore(controller.store);
  const visible = s.checked.length > 0;
  const canWrite =
    s.snapshot.phase === "online" &&
    !compatBlocksWrites(s.snapshot) &&
    !s.busy;

  const distinctAccounts = useMemo(
    () => new Set(s.checked.map((r) => r.account)).size,
    [s.checked],
  );
  const crossAccount = distinctAccounts > 1;
  const moveDisabled = !canWrite || crossAccount;

  const allCheckedStarred = useMemo(() => {
    if (s.checked.length === 0) return false;
    const known = new Map<string, UiSummary>();
    for (const row of s.rows) known.set(messageKey(row), row);
    for (const row of s.threadRows) {
      const key = messageKey(row);
      if (!known.has(key)) known.set(key, row);
    }
    if (s.selectedRow) {
      const key = messageKey(s.selectedRow);
      if (!known.has(key)) known.set(key, s.selectedRow);
    }
    return s.checked.every(
      (id) => known.get(messageKey(id))?.flagged === true,
    );
  }, [s.checked, s.rows, s.threadRows, s.selectedRow]);

  const [narrow, setNarrow] = useState(false);
  useEffect(() => {
    const stage = stageRef?.current;
    if (!stage) return;
    const update = (width: number) => {
      if (width > 0) setNarrow(width <= BATCH_PILL_NARROW_WIDTH);
    };
    update(stage.clientWidth || stage.getBoundingClientRect().width);
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver((entries) => {
      const entry = entries[0];
      const width =
        entry?.contentRect?.width ??
        stage.clientWidth ??
        stage.getBoundingClientRect().width;
      update(width);
    });
    observer.observe(stage);
    return () => observer.disconnect();
  }, [stageRef]);

  const pillRef = useRef<HTMLDivElement>(null);
  const hadFocusRef = useRef(false);
  const prevVisibleRef = useRef(visible);

  useIsoLayoutEffect(() => {
    const wasVisible = prevVisibleRef.current;
    prevVisibleRef.current = visible;
    if (wasVisible && !visible) {
      const active =
        typeof document !== "undefined" ? document.activeElement : null;
      const lostToBody =
        active === null ||
        active === document.body ||
        active === document.documentElement;
      if (hadFocusRef.current && lostToBody) {
        restoreFocus?.();
      }
      hadFocusRef.current = false;
    }
  }, [visible, restoreFocus]);

  const supportsFocusGroup =
    typeof HTMLElement !== "undefined" && "focusGroup" in HTMLElement.prototype;

  const focusableIds = useMemo(() => {
    const ids: string[] = [];
    if (canWrite) {
      ids.push("mark-read", "mark-unread", "star", "archive");
      if (!narrow) {
        ids.push("move", "delete");
      }
    }
    if (narrow && !s.busy) {
      ids.push("more");
    }
    if (!s.busy) {
      ids.push("clear");
    }
    return ids;
  }, [canWrite, narrow, s.busy]);

  const [activeActionId, setActiveActionId] = useState<string>("mark-read");
  const tabbableActionId = focusableIds.includes(activeActionId)
    ? activeActionId
    : (focusableIds[0] ?? "clear");

  const tabIndexFor = (id: string) =>
    supportsFocusGroup ? undefined : id === tabbableActionId ? 0 : -1;

  const handlePillFocus = useCallback((e: FocusEvent<HTMLDivElement>) => {
    hadFocusRef.current = true;
    const target = e.target as HTMLElement | null;
    const actionId = target?.getAttribute?.("data-pill-action");
    if (actionId) setActiveActionId(actionId);
  }, []);

  const handlePillBlur = useCallback((e: FocusEvent<HTMLDivElement>) => {
    const related = e.relatedTarget;
    if (related instanceof Node && pillRef.current?.contains(related)) {
      return;
    }
    if (related !== null) {
      hadFocusRef.current = false;
    }
  }, []);

  const handleToolbarKeyDown = useCallback(
    (e: KeyboardEvent<HTMLDivElement>) => {
      if (supportsFocusGroup) return;
      if (e.metaKey || e.ctrlKey || e.altKey) return;
      if (
        e.key !== "ArrowRight" &&
        e.key !== "ArrowLeft" &&
        e.key !== "Home" &&
        e.key !== "End"
      ) {
        return;
      }
      const pill = pillRef.current;
      if (!pill || typeof document === "undefined") return;
      const buttons = Array.from(
        pill.querySelectorAll<HTMLButtonElement>("button:not(:disabled)"),
      );
      if (buttons.length === 0) return;
      const current = buttons.indexOf(
        document.activeElement as HTMLButtonElement,
      );
      if (current < 0) return;

      const rtl =
        typeof window !== "undefined" &&
        typeof window.getComputedStyle === "function" &&
        window.getComputedStyle(pill).direction === "rtl";

      let nextIndex = current;
      if (e.key === "Home") {
        nextIndex = 0;
      } else if (e.key === "End") {
        nextIndex = buttons.length - 1;
      } else {
        const delta =
          e.key === "ArrowRight" ? (rtl ? -1 : 1) : rtl ? 1 : -1;
        nextIndex = (current + delta + buttons.length) % buttons.length;
      }
      e.preventDefault();
      buttons[nextIndex]?.focus();
    },
    [supportsFocusGroup],
  );

  if (!visible) return null;

  const starLabel = allCheckedStarred
    ? m.mailbox_batch_unstar()
    : m.mailbox_batch_star();

  return (
    <div
      ref={pillRef}
      className={`batch-pill${narrow ? " is-narrow" : ""}`}
      role="toolbar"
      aria-label={m.mailbox_batch_toolbar_label()}
      aria-orientation="horizontal"
      {...({ focusgroup: "toolbar wrap" } as Record<string, string>)}
      onKeyDown={handleToolbarKeyDown}
      onFocus={handlePillFocus}
      onBlur={handlePillBlur}
    >
      <span className="batch-pill-count" aria-live="polite" aria-atomic="true">
        {plural(s.checked.length, {
          one: m.mailbox_batch_selected_one,
          other: m.mailbox_batch_selected_other,
        })}
      </span>
      <span
        className="batch-pill-divider"
        role="separator"
        aria-orientation="vertical"
      />
      <div className="batch-pill-actions">
        <StudioTooltip
          label={m.mailbox_batch_mark_read()}
          roleType="label"
          side="top"
        >
          <button
            type="button"
            className="icon-button batch-pill-btn"
            data-pill-action="mark-read"
            tabIndex={tabIndexFor("mark-read")}
            aria-label={m.mailbox_batch_mark_read()}
            disabled={!canWrite}
            onClick={() =>
              void controller.perform({
                action: "mark",
                flag: "seen",
                value: true,
              })
            }
          >
            <Icon name="mail-open" />
          </button>
        </StudioTooltip>
        <StudioTooltip
          label={m.mailbox_batch_mark_unread()}
          roleType="label"
          side="top"
        >
          <button
            type="button"
            className="icon-button batch-pill-btn"
            data-pill-action="mark-unread"
            tabIndex={tabIndexFor("mark-unread")}
            aria-label={m.mailbox_batch_mark_unread()}
            disabled={!canWrite}
            onClick={() =>
              void controller.perform({
                action: "mark",
                flag: "seen",
                value: false,
              })
            }
          >
            <Icon name="mail-unread" />
          </button>
        </StudioTooltip>
        <StudioTooltip label={starLabel} roleType="label" side="top">
          <button
            type="button"
            className={`icon-button batch-pill-btn${allCheckedStarred ? " starred" : ""}`}
            data-pill-action="star"
            tabIndex={tabIndexFor("star")}
            aria-label={starLabel}
            aria-pressed={allCheckedStarred}
            disabled={!canWrite}
            onClick={() =>
              void controller.perform({
                action: "mark",
                flag: "flagged",
                value: !allCheckedStarred,
              })
            }
          >
            <Icon name="star" />
          </button>
        </StudioTooltip>
        <StudioTooltip
          label={m.mailbox_batch_archive()}
          roleType="label"
          side="top"
        >
          <button
            type="button"
            className="icon-button batch-pill-btn"
            data-pill-action="archive"
            tabIndex={tabIndexFor("archive")}
            aria-label={m.mailbox_batch_archive()}
            disabled={!canWrite}
            onClick={() => void controller.perform({ action: "archive" })}
          >
            <Icon name="archive" />
          </button>
        </StudioTooltip>
        {narrow ? (
          <StudioDropdownMenu
            className="batch-pill-overflow"
            contentClassName="batch-pill-overflow-panel"
            contentLabel={m.mailbox_batch_more_actions()}
            align="end"
            side="top"
            trigger={
              <StudioTooltip
                label={m.mailbox_batch_more_actions()}
                roleType="label"
                side="top"
              >
                <button
                  type="button"
                  className="icon-button batch-pill-btn"
                  data-pill-action="more"
                  tabIndex={tabIndexFor("more")}
                  aria-label={m.mailbox_batch_more_actions()}
                  disabled={s.busy}
                >
                  <Icon name="more" />
                </button>
              </StudioTooltip>
            }
          >
            <StudioDropdownMenuItem
              disabled={moveDisabled}
              onSelect={() => {
                if (moveDisabled) return;
                controller.requestAction("move");
              }}
            >
              <Icon name="folder" />
              <span>{m.mailbox_batch_move()}</span>
            </StudioDropdownMenuItem>
            {crossAccount && (
              <StudioDropdownMenuMeta className="batch-pill-overflow-hint">
                {m.mailbox_error_cross_account()}
              </StudioDropdownMenuMeta>
            )}
            <StudioDropdownMenuSeparator />
            <StudioDropdownMenuItem
              tone="danger"
              disabled={!canWrite}
              onSelect={() => {
                if (!canWrite) return;
                controller.requestAction("delete");
              }}
            >
              <Icon name="trash" />
              <span>{m.mailbox_batch_delete()}</span>
            </StudioDropdownMenuItem>
          </StudioDropdownMenu>
        ) : (
          <>
            <StudioTooltip
              label={
                crossAccount
                  ? m.mailbox_error_cross_account()
                  : m.mailbox_batch_move()
              }
              roleType={crossAccount ? "description" : "label"}
              side="top"
            >
              <button
                type="button"
                className="icon-button batch-pill-btn"
                data-pill-action="move"
                tabIndex={tabIndexFor("move")}
                aria-label={m.mailbox_batch_move()}
                disabled={!canWrite}
                aria-disabled={moveDisabled ? "true" : undefined}
                onClick={() => {
                  if (moveDisabled) return;
                  controller.requestAction("move");
                }}
              >
                <Icon name="folder" />
              </button>
            </StudioTooltip>
            <StudioTooltip
              label={m.mailbox_batch_delete()}
              roleType="label"
              side="top"
            >
              <button
                type="button"
                className="icon-button batch-pill-btn batch-pill-danger"
                data-pill-action="delete"
                tabIndex={tabIndexFor("delete")}
                aria-label={m.mailbox_batch_delete()}
                disabled={!canWrite}
                onClick={() => controller.requestAction("delete")}
              >
                <Icon name="trash" />
              </button>
            </StudioTooltip>
          </>
        )}
      </div>
      <span
        className="batch-pill-divider"
        role="separator"
        aria-orientation="vertical"
      />
      <StudioTooltip
        label={m.mailbox_batch_clear_selection()}
        roleType="label"
        side="top"
      >
        <button
          type="button"
          className="icon-button batch-pill-btn batch-pill-clear"
          data-pill-action="clear"
          tabIndex={tabIndexFor("clear")}
          aria-label={m.mailbox_batch_clear_selection()}
          disabled={s.busy}
          onClick={() => {
            const focusInPill = Boolean(
              pillRef.current &&
                typeof document !== "undefined" &&
                document.activeElement &&
                pillRef.current.contains(document.activeElement),
            );
            if (focusInPill) {
              restoreFocus?.();
            }
            controller.selectLoaded(false);
          }}
        >
          <Icon name="close" />
        </button>
      </StudioTooltip>
    </div>
  );
}
