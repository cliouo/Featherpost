import { m } from "@featherpost/i18n/messages";
import { memo, type MouseEvent } from "react";

import { Icon } from "../app/Icon";
import type { UiSummary } from "../bridge/types";
import type { UiLocale } from "../i18n";
import { Checkbox } from "../ui/Checkbox";
import { StudioTooltip } from "../ui/Tooltip";
import { displayName, shortDate } from "./format";

export interface MessageRowProps {
  row: UiSummary;
  rowKey: string;
  globalIndex: number;
  setSize: number;
  selected: boolean;
  checked: boolean;
  busy: boolean;
  isTabbable: boolean;
  accountLabel: string | null;
  locale: UiLocale;
  onOpen: (key: string) => void;
  onCheckedChange: (key: string, next: boolean, range: boolean) => void;
  onRowFocus: (globalIndex: number, control: "open" | "check") => void;
  onRowContextMenu: (e: MouseEvent, row: UiSummary) => void;
  onRender?: (key: string) => void;
}

export const MessageRow = memo(function MessageRow({
  row,
  rowKey,
  globalIndex,
  setSize,
  selected,
  checked,
  busy,
  isTabbable,
  accountLabel,
  locale: _locale,
  onOpen,
  onCheckedChange,
  onRowFocus,
  onRowContextMenu,
  onRender,
}: MessageRowProps) {
  onRender?.(rowKey);
  return (
    <article
      role="listitem"
      aria-setsize={setSize}
      aria-posinset={globalIndex + 1}
      data-index={globalIndex}
      className={`message-row ${selected ? "selected" : ""} ${!row.seen ? "unread" : ""} ${checked ? "checked" : ""}`}
      onContextMenu={(e) => onRowContextMenu(e, row)}
    >
      <span className="row-marker" aria-hidden="true" />
      <Checkbox
        className="row-check"
        tabIndex={isTabbable ? 0 : -1}
        aria-label={
          row.subject
            ? m.studio_list_select({ subject: row.subject })
            : m.studio_list_select_untitled()
        }
        checked={checked}
        disabled={busy}
        onFocus={() => onRowFocus(globalIndex, "check")}
        onCheckedChange={(next, details) =>
          onCheckedChange(rowKey, next, details.shiftKey)
        }
      />
      <button
        className="message-open"
        tabIndex={isTabbable ? 0 : -1}
        aria-current={selected ? "true" : undefined}
        onFocus={() => onRowFocus(globalIndex, "open")}
        onClick={() => onOpen(rowKey)}
      >
        <span className="row-top">
          <strong>{displayName(row.sender) || row.sender}</strong>
          {accountLabel !== null && (
            <span className="row-account" title={accountLabel}>
              {accountLabel}
            </span>
          )}
          <time>{shortDate(row.sort_at)}</time>
        </span>
        <span className="row-bottom">
          <span className="row-subject">
            {row.subject || m.studio_message_no_subject()}
          </span>
          <span className="row-snippet">{row.snippet}</span>
          <span className="row-extras">
            {row.thread_muted && (
              <StudioTooltip
                label={m.mailbox_mute_badge()}
                roleType="description"
                side="top"
              >
                <span
                  className="row-muted-badge"
                  role="img"
                  aria-label={m.mailbox_mute_badge()}
                >
                  <Icon name="bell-off" />
                </span>
              </StudioTooltip>
            )}
            {row.has_attachments && <Icon name="paperclip" />}
            {row.flagged && <Icon name="star" />}
            {row.answered && <Icon name="reply" />}
          </span>
        </span>
      </button>
    </article>
  );
});
