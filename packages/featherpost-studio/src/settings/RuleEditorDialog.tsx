import { m } from "@featherpost/i18n/messages";
import { useEffect, useMemo, useRef, useState } from "react";

import { StudioDialog } from "../app/Dialog";
import { BridgeError, bridgeErrorText } from "../bridge/errors";
import type {
  UiBackfillPreview,
  UiFolder,
  UiInboxRule,
  UiInboxRulesSnapshot,
  UiRuleAction,
  UiRuleMatchKind,
} from "../bridge/types";
import {
  MAX_INBOX_RULES,
  accountHasArchiveFolder,
  backfillResultToast,
  generateRuleId,
  normalizeInboxRule,
  selectableMoveFolders,
  validateRuleDraft,
  type RuleEditorPreset,
} from "../declutter";
import type { Host } from "../host/host";
import { useUiLocale } from "../i18n";
import { plural } from "../mailbox/format";
import { Checkbox } from "../ui/Checkbox";
import { Select, type SelectOption } from "../ui/Select";
import "./rule-editor.css";

export interface RuleEditorDialogProps {
  host: Host;
  accounts: ReadonlyArray<{ id: string; label: string }>;
  rule?: UiInboxRule | null;
  preset?: RuleEditorPreset | null;
  initialSnapshot?: UiInboxRulesSnapshot | null;
  foldersByAccount?: Readonly<Record<string, readonly UiFolder[]>>;
  onSaved?: (snapshot: UiInboxRulesSnapshot, savedRule: UiInboxRule) => void;
  onClose: () => void;
}

const PREVIEW_DEBOUNCE_MS = 180;

export function RuleEditorDialog({
  host,
  accounts,
  rule = null,
  preset = null,
  initialSnapshot = null,
  foldersByAccount,
  onSaved,
  onClose,
}: RuleEditorDialogProps) {
  useUiLocale();
  const isEditing = rule !== null;

  const [matchKind, setMatchKind] = useState<UiRuleMatchKind>(
    rule?.match_kind ?? preset?.match_kind ?? "sender",
  );
  const [pattern, setPattern] = useState<string>(
    rule?.pattern ?? preset?.pattern ?? "",
  );
  const [account, setAccount] = useState<string>(
    rule?.account ?? preset?.account ?? "",
  );
  const [actionType, setActionType] = useState<UiRuleAction["type"]>(
    rule?.action.type ?? preset?.action?.type ?? "archive",
  );
  const [targetFolder, setTargetFolder] = useState<string>(
    rule?.action.type === "move_to_folder"
      ? rule.action.folder
      : preset?.action?.type === "move_to_folder"
        ? preset.action.folder
        : "",
  );
  const [userTouchedAction, setUserTouchedAction] = useState(false);
  const [archiveFallbackNote, setArchiveFallbackNote] = useState(false);

  const [folderMap, setFolderMap] = useState<Record<string, readonly UiFolder[]>>(
    () => (foldersByAccount ? { ...foldersByAccount } : {}),
  );
  const [snapshot, setSnapshot] = useState<UiInboxRulesSnapshot | null>(
    initialSnapshot,
  );
  // MUST default to unchecked (false).
  const [runBackfill, setRunBackfill] = useState(false);
  const [preview, setPreview] = useState<UiBackfillPreview | null>(null);
  const [previewLoading, setPreviewLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const previewSeqRef = useRef(0);
  const cancelRef = useRef<HTMLButtonElement>(null);

  // Sync externally passed snapshot if it updates.
  useEffect(() => {
    if (initialSnapshot) setSnapshot(initialSnapshot);
  }, [initialSnapshot]);

  // Load current inbox rules snapshot when opened in-place without one.
  useEffect(() => {
    if (snapshot !== null || !host.bridge.getInboxRules) return;
    let alive = true;
    void host.bridge
      .getInboxRules()
      .then((loaded) => {
        if (alive) setSnapshot(loaded);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [host.bridge, snapshot]);

  // Load folders for the selected single account on demand.
  useEffect(() => {
    if (!account || folderMap[account]) return;
    let alive = true;
    void host.bridge
      .folders(account)
      .then((folders) => {
        if (!alive) return;
        setFolderMap((prev) => ({ ...prev, [account]: folders }));
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [account, folderMap, host.bridge]);

  const currentAccountFolders = account ? folderMap[account] : undefined;
  const moveFolders = useMemo(
    () => (currentAccountFolders ? selectableMoveFolders(currentAccountFolders) : []),
    [currentAccountFolders],
  );

  // When opened from a message/sender with preferArchive and the account lacks an Archive folder,
  // automatically fall back to mark_read with a subtle note.
  useEffect(() => {
    if (
      !isEditing &&
      preset?.preferArchive &&
      !userTouchedAction &&
      actionType === "archive" &&
      currentAccountFolders !== undefined &&
      !accountHasArchiveFolder(currentAccountFolders)
    ) {
      setActionType("mark_read");
      setArchiveFallbackNote(true);
    }
  }, [
    actionType,
    currentAccountFolders,
    isEditing,
    preset?.preferArchive,
    userTouchedAction,
  ]);

  // MoveToFolder requires a specific single account.
  useEffect(() => {
    if (actionType !== "move_to_folder") return;
    if (!account && accounts.length > 0) {
      setAccount(accounts[0]!.id);
    }
  }, [account, accounts, actionType]);

  // Keep targetFolder valid when switching accounts/folders for MoveToFolder.
  useEffect(() => {
    if (actionType !== "move_to_folder") return;
    if (moveFolders.length === 0) return;
    if (!targetFolder || !moveFolders.some((f) => f.name === targetFolder)) {
      setTargetFolder(moveFolders[0]!.name);
    }
  }, [actionType, moveFolders, targetFolder]);

  const draftRule = useMemo<UiInboxRule>(() => {
    const action: UiRuleAction =
      actionType === "move_to_folder"
        ? { type: "move_to_folder", folder: targetFolder.trim() }
        : { type: actionType };
    return {
      id: rule?.id ?? "draft_preview",
      enabled: rule?.enabled ?? true,
      ...(account.trim() ? { account: account.trim() } : {}),
      match_kind: matchKind,
      pattern: pattern.trim(),
      action,
    };
  }, [account, actionType, matchKind, pattern, rule?.enabled, rule?.id, targetFolder]);

  const showBackfill =
    !isEditing &&
    actionType !== "mute_notify" &&
    typeof host.bridge.previewInboxRuleBackfill === "function" &&
    typeof host.bridge.applyInboxRuleBackfill === "function";

  // Debounced live preview for the backfill checkbox.
  useEffect(() => {
    if (!showBackfill) {
      setPreview(null);
      setPreviewLoading(false);
      setRunBackfill(false);
      return;
    }
    const validationError = validateRuleDraft(draftRule);
    if (validationError !== null) {
      setPreview(null);
      setPreviewLoading(false);
      setRunBackfill(false);
      return;
    }
    const seq = ++previewSeqRef.current;
    setPreviewLoading(true);
    const timer = setTimeout(() => {
      void host.bridge
        .previewInboxRuleBackfill!(normalizeInboxRule(draftRule))
        .then((res) => {
          if (previewSeqRef.current !== seq) return;
          setPreview(res);
          setPreviewLoading(false);
          if (res.matched === 0) setRunBackfill(false);
        })
        .catch(() => {
          if (previewSeqRef.current !== seq) return;
          setPreview(null);
          setPreviewLoading(false);
        });
    }, PREVIEW_DEBOUNCE_MS);
    return () => {
      clearTimeout(timer);
    };
  }, [draftRule, host.bridge, showBackfill]);

  const handleMatchKindChange = (nextKind: UiRuleMatchKind) => {
    setMatchKind(nextKind);
    setError(null);
    if (nextKind === "domain") {
      const trimmed = pattern.trim();
      const at = trimmed.lastIndexOf("@");
      if (at > 0 && at < trimmed.length - 1) {
        setPattern(trimmed.slice(at + 1).toLowerCase());
      }
    } else if (
      nextKind === "sender" &&
      preset?.pattern &&
      preset.pattern.includes("@") &&
      !pattern.includes("@")
    ) {
      setPattern(preset.pattern);
    }
  };

  const handleActionChange = (next: string) => {
    const nextAction = next as UiRuleAction["type"];
    setUserTouchedAction(true);
    setArchiveFallbackNote(false);
    setActionType(nextAction);
    setError(null);
    if (nextAction === "move_to_folder" && !account && accounts.length > 0) {
      setAccount(accounts[0]!.id);
    }
  };

  const accountOptions: SelectOption[] = useMemo(() => {
    const list: SelectOption[] = [];
    if (actionType !== "move_to_folder") {
      list.push({
        value: "",
        label: m.settings_declutter_account_all(),
        text: m.settings_declutter_account_all(),
      });
    }
    for (const acc of accounts) {
      list.push({ value: acc.id, label: acc.label, text: acc.label });
    }
    if (account && !accounts.some((a) => a.id === account)) {
      list.push({ value: account, label: account, text: account });
    }
    return list;
  }, [account, accounts, actionType]);

  const actionOptions: SelectOption[] = [
    {
      value: "archive",
      label: m.settings_declutter_action_archive(),
      text: m.settings_declutter_action_archive(),
    },
    {
      value: "mark_read",
      label: m.settings_declutter_action_mark_read(),
      text: m.settings_declutter_action_mark_read(),
    },
    {
      value: "move_to_folder",
      label: m.settings_declutter_action_move_label(),
      text: m.settings_declutter_action_move_label(),
    },
    {
      value: "mute_notify",
      label: m.settings_declutter_action_mute(),
      text: m.settings_declutter_action_mute(),
    },
  ];

  const folderOptions: SelectOption[] = useMemo(() => {
    const opts = moveFolders.map((f) => ({
      value: f.name,
      label: f.display_name || f.name,
      text: f.display_name || f.name,
    }));
    if (
      targetFolder &&
      targetFolder.toUpperCase() !== "INBOX" &&
      !opts.some((o) => o.value === targetFolder)
    ) {
      opts.push({ value: targetFolder, label: targetFolder, text: targetFolder });
    }
    return opts;
  }, [moveFolders, targetFolder]);

  const handleSave = async () => {
    if (saving) return;
    const candidate: UiInboxRule = normalizeInboxRule({
      ...draftRule,
      id: rule?.id ?? generateRuleId(),
    });
    const validation = validateRuleDraft(candidate);
    if (validation) {
      setError(validation);
      return;
    }
    if (!host.bridge.getInboxRules || !host.bridge.setInboxRules) {
      setError(m.settings_declutter_unsupported());
      return;
    }

    setSaving(true);
    setError(null);
    try {
      const base = snapshot ?? (await host.bridge.getInboxRules());
      if (!base.persisted) {
        setSnapshot(base);
        setError(m.settings_declutter_not_persisted());
        return;
      }
      let nextRules: UiInboxRule[];
      if (isEditing && rule) {
        const exists = base.rules.some((r) => r.id === rule.id);
        nextRules = exists
          ? base.rules.map((r) => (r.id === rule.id ? candidate : r))
          : [...base.rules, candidate];
      } else {
        if (base.rules.length >= MAX_INBOX_RULES) {
          setError(m.settings_declutter_limit_reached({ max: MAX_INBOX_RULES }));
          return;
        }
        nextRules = [...base.rules, candidate];
      }

      const savedSnapshot = await host.bridge.setInboxRules(
        nextRules,
        base.revision,
      );
      setSnapshot(savedSnapshot);

      if (
        showBackfill &&
        runBackfill &&
        host.bridge.applyInboxRuleBackfill
      ) {
        try {
          const backfill = await host.bridge.applyInboxRuleBackfill(candidate);
          host.notify(backfillResultToast(backfill));
        } catch {
          host.notify(m.settings_declutter_backfill_failed());
        }
      } else {
        host.notify(m.settings_declutter_saved());
      }

      onSaved?.(savedSnapshot, candidate);
      onClose();
    } catch (saveError) {
      if (
        saveError instanceof BridgeError &&
        saveError.detail.reason === "rules_conflict"
      ) {
        try {
          const latest = await host.bridge.getInboxRules();
          setSnapshot(latest);
        } catch {
          // Keep conflict error visible even if reload fails.
        }
        setError(m.settings_declutter_conflict());
      } else {
        setError(
          saveError instanceof BridgeError
            ? bridgeErrorText(saveError.detail)
            : m.common_bridge_error_failed(),
        );
      }
    } finally {
      setSaving(false);
    }
  };

  const backfillCountText = previewLoading
    ? m.settings_declutter_backfill_preview_loading()
    : preview === null
      ? ""
      : preview.matched === 0
        ? m.settings_declutter_backfill_preview_none()
        : preview.truncated
          ? m.settings_declutter_backfill_preview_truncated({
              count: preview.matched,
              cap: preview.cap,
            })
          : plural(preview.matched, {
              one: m.settings_declutter_backfill_preview_count_one,
              other: m.settings_declutter_backfill_preview_count_other,
            });

  const backfillDisabled =
    saving || previewLoading || preview === null || preview.matched === 0;

  const patternPlaceholder =
    matchKind === "sender"
      ? m.settings_declutter_placeholder_sender()
      : matchKind === "domain"
        ? m.settings_declutter_placeholder_domain()
        : m.settings_declutter_placeholder_subject();

  return (
    <StudioDialog
      variant="dialog"
      role="dialog"
      title={
        isEditing
          ? m.settings_declutter_dialog_edit_title()
          : m.settings_declutter_dialog_create_title()
      }
      busy={saving}
      dismissOnOutsideClick
      initialFocusRef={cancelRef}
      contentClassName="declutter-rule-dialog"
      onClose={onClose}
    >
      <form
        className="declutter-rule-form"
        onSubmit={(e) => {
          e.preventDefault();
          void handleSave();
        }}
      >
        <div className="declutter-field">
          <span className="declutter-field-label">
            {m.settings_declutter_field_match_kind()}
          </span>
          <div
            className="declutter-match-segment"
            role="group"
            aria-label={m.settings_declutter_field_match_kind()}
          >
            {(
              [
                ["sender", m.settings_declutter_match_sender()],
                ["domain", m.settings_declutter_match_domain()],
                ["subject_contains", m.settings_declutter_match_subject()],
              ] as const
            ).map(([kind, label]) => (
              <button
                key={kind}
                type="button"
                className={`declutter-segment-btn${matchKind === kind ? " active" : ""}`}
                aria-pressed={matchKind === kind}
                disabled={saving}
                onClick={() => handleMatchKindChange(kind)}
              >
                {label}
              </button>
            ))}
          </div>
        </div>

        <label className="declutter-field">
          <span className="declutter-field-label">
            {m.settings_declutter_field_pattern()}
          </span>
          <input
            type="text"
            className="declutter-input"
            value={pattern}
            maxLength={256}
            placeholder={patternPlaceholder}
            disabled={saving}
            onChange={(e) => {
              setPattern(e.target.value);
              setError(null);
            }}
          />
        </label>

        <div className="declutter-field-pair">
          <div className="declutter-field">
            <span className="declutter-field-label">
              {m.settings_declutter_field_account()}
            </span>
            <Select
              aria-label={m.settings_declutter_field_account()}
              value={account}
              options={accountOptions}
              disabled={saving}
              onValueChange={(next) => {
                setAccount(next);
                setError(null);
              }}
            />
          </div>

          <div className="declutter-field">
            <span className="declutter-field-label">
              {m.settings_declutter_field_action()}
            </span>
            <Select
              aria-label={m.settings_declutter_field_action()}
              value={actionType}
              options={actionOptions}
              disabled={saving}
              onValueChange={handleActionChange}
            />
          </div>
        </div>

        {archiveFallbackNote && (
          <p className="declutter-field-note" role="status">
            {m.settings_declutter_no_archive_fallback()}
          </p>
        )}

        {actionType === "move_to_folder" && (
          <div className="declutter-field">
            <span className="declutter-field-label">
              {m.settings_declutter_field_folder()}
            </span>
            {!account ? (
              <p className="declutter-field-note" role="status">
                {m.settings_declutter_move_requires_account()}
              </p>
            ) : folderOptions.length === 0 ? (
              <p className="declutter-field-note" role="status">
                {m.settings_declutter_folder_none()}
              </p>
            ) : (
              <Select
                aria-label={m.settings_declutter_field_folder()}
                value={targetFolder || null}
                placeholder={m.settings_declutter_folder_placeholder()}
                options={folderOptions}
                disabled={saving}
                onValueChange={(next) => {
                  setTargetFolder(next);
                  setError(null);
                }}
              />
            )}
          </div>
        )}

        {showBackfill && (
          <div className="declutter-backfill-row">
            <label className="declutter-backfill-label">
              <Checkbox
                checked={runBackfill}
                disabled={backfillDisabled}
                aria-label={m.settings_declutter_backfill_checkbox()}
                onCheckedChange={(checked) => setRunBackfill(checked)}
              />
              <span>{m.settings_declutter_backfill_checkbox()}</span>
            </label>
            {backfillCountText && (
              <small className="declutter-backfill-count" role="status">
                {backfillCountText}
              </small>
            )}
          </div>
        )}

        {error && (
          <div className="notice error declutter-error" role="alert">
            {error}
          </div>
        )}

        <div className="sheet-actions">
          <button
            ref={cancelRef}
            type="button"
            className="text-button"
            disabled={saving}
            onClick={onClose}
          >
            {m.mailbox_action_cancel()}
          </button>
          <button
            type="submit"
            className="primary-button"
            disabled={saving}
          >
            {saving
              ? m.settings_declutter_saving()
              : m.settings_declutter_save()}
          </button>
        </div>
      </form>
    </StudioDialog>
  );
}
