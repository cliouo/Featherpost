import { m } from "@featherpost/i18n/messages";
import { useCallback, useEffect, useMemo, useState } from "react";

import { BridgeError, bridgeErrorText } from "../bridge/errors";
import type {
  UiFolder,
  UiInboxRule,
  UiInboxRulesSnapshot,
} from "../bridge/types";
import { MAX_INBOX_RULES, accountHasArchiveFolder } from "../declutter";
import type { Host } from "../host/host";
import { useStore } from "../host/hooks";
import { useUiLocale } from "../i18n";
import { Switch } from "../ui";
import type { SettingsController } from "./controller";
import { RuleEditorDialog } from "./RuleEditorDialog";

function matchKindLabel(kind: UiInboxRule["match_kind"]): string {
  switch (kind) {
    case "sender":
      return m.settings_declutter_match_sender();
    case "domain":
      return m.settings_declutter_match_domain();
    case "subject_contains":
      return m.settings_declutter_match_subject();
  }
}

function actionLabel(rule: UiInboxRule): string {
  switch (rule.action.type) {
    case "archive":
      return m.settings_declutter_action_archive();
    case "mark_read":
      return m.settings_declutter_action_mark_read();
    case "move_to_folder":
      return m.settings_declutter_action_move({ folder: rule.action.folder });
    case "mute_notify":
      return m.settings_declutter_action_mute();
  }
}

/**
 * Zero-bloat Settings › Auto-Declutter section (ADR-0052):
 * Renders ONLY ONE flat inbox-rules list with immediate atomic saves.
 */
export function Declutter({
  host,
  controller,
}: {
  host: Host;
  controller: SettingsController;
}) {
  useUiLocale();
  const s = useStore(controller.store);
  const hostState = useStore(host.state);
  const online = s.online || hostState.snapshot.phase === "online";

  const [snapshot, setSnapshot] = useState<UiInboxRulesSnapshot | null>(null);
  const [foldersByAccount, setFoldersByAccount] = useState<
    Record<string, readonly UiFolder[]>
  >({});
  const [loading, setLoading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [unsupported, setUnsupported] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [dialogState, setDialogState] = useState<
    { mode: "create" } | { mode: "edit"; rule: UiInboxRule } | null
  >(null);

  const accounts = useMemo(() => {
    if (s.profiles && s.profiles.length > 0) {
      return s.profiles.map((p) => ({
        id: p.id,
        label: p.display_name.trim() || p.address.trim() || p.id,
      }));
    }
    return hostState.snapshot.accounts.map((a) => ({
      id: a.account,
      label: a.account,
    }));
  }, [hostState.snapshot.accounts, s.profiles]);

  const accountLabel = useCallback(
    (accountId?: string | null) => {
      if (!accountId) return m.settings_declutter_account_all();
      return (
        accounts.find((a) => a.id === accountId)?.label ?? accountId
      );
    },
    [accounts],
  );

  const loadRules = useCallback(async () => {
    if (!host.bridge.getInboxRules) {
      setUnsupported(true);
      setLoading(false);
      return;
    }
    setLoading(true);
    try {
      const loaded = await host.bridge.getInboxRules();
      setSnapshot(loaded);
      setUnsupported(false);
      setError(null);
    } catch (loadError) {
      if (
        loadError instanceof BridgeError &&
        loadError.detail.reason === "declutter_unsupported"
      ) {
        setUnsupported(true);
        setError(null);
      } else {
        setError(
          loadError instanceof BridgeError
            ? bridgeErrorText(loadError.detail)
            : m.common_bridge_error_failed(),
        );
      }
    } finally {
      setLoading(false);
    }
  }, [host.bridge]);

  useEffect(() => {
    void loadRules();
  }, [loadRules]);

  // Fetch folders for accounts referenced by rules so inline folder warnings are accurate.
  useEffect(() => {
    if (!online || !snapshot) return;
    const needed = new Set<string>();
    for (const rule of snapshot.rules) {
      if (rule.account && !foldersByAccount[rule.account]) {
        needed.add(rule.account);
      }
    }
    if (needed.size === 0) return;
    let alive = true;
    for (const accountId of needed) {
      void host.bridge
        .folders(accountId)
        .then((folders) => {
          if (!alive) return;
          setFoldersByAccount((prev) => ({ ...prev, [accountId]: folders }));
        })
        .catch(() => {});
    }
    return () => {
      alive = false;
    };
  }, [foldersByAccount, host.bridge, online, snapshot]);

  const commitRules = async (nextRules: UiInboxRule[]) => {
    if (!snapshot || !host.bridge.setInboxRules || busy) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      const updated = await host.bridge.setInboxRules(
        nextRules,
        snapshot.revision,
      );
      setSnapshot(updated);
    } catch (saveError) {
      if (
        saveError instanceof BridgeError &&
        saveError.detail.reason === "rules_conflict"
      ) {
        setNotice(m.settings_declutter_conflict());
        host.notify(m.settings_declutter_conflict());
        await loadRules();
      } else {
        setError(
          saveError instanceof BridgeError
            ? bridgeErrorText(saveError.detail)
            : m.common_bridge_error_failed(),
        );
      }
    } finally {
      setBusy(false);
    }
  };

  const toggleRule = (rule: UiInboxRule, enabled: boolean) => {
    if (!snapshot) return;
    const next = snapshot.rules.map((r) =>
      r.id === rule.id ? { ...r, enabled } : r,
    );
    void commitRules(next);
  };

  const moveRule = (index: number, delta: -1 | 1) => {
    if (!snapshot) return;
    const target = index + delta;
    if (target < 0 || target >= snapshot.rules.length) return;
    const next = [...snapshot.rules];
    const [moved] = next.splice(index, 1);
    next.splice(target, 0, moved!);
    void commitRules(next);
  };

  const deleteRule = (ruleId: string) => {
    if (!snapshot) return;
    const next = snapshot.rules.filter((r) => r.id !== ruleId);
    void commitRules(next);
  };

  const ruleWarning = (rule: UiInboxRule): string | null => {
    if (!rule.account) return null;
    const folders = foldersByAccount[rule.account];
    if (!folders) return null;
    if (rule.action.type === "archive" && !accountHasArchiveFolder(folders)) {
      return m.settings_declutter_warn_no_archive();
    }
    if (rule.action.type === "move_to_folder") {
      const target = rule.action.folder;
      const present = folders.some((f) => f.present && f.name === target);
      if (!present) return m.settings_declutter_warn_folder_missing();
    }
    return null;
  };

  const rules = snapshot?.rules ?? [];
  const persisted = snapshot?.persisted ?? true;
  const canEdit = online && !busy && !loading && !unsupported && persisted;

  return (
    <div className="declutter-settings">
      <div className="declutter-header">
        <div>
          <div className="declutter-title-line">
            <h3>{m.settings_declutter_heading()}</h3>
            <span className="declutter-count">
              {m.settings_declutter_count({
                count: rules.length,
                max: MAX_INBOX_RULES,
              })}
            </span>
          </div>
          <p className="declutter-subtitle">{m.settings_declutter_subtitle()}</p>
        </div>
        <button
          type="button"
          className="primary"
          disabled={!canEdit || rules.length >= MAX_INBOX_RULES}
          onClick={() => setDialogState({ mode: "create" })}
        >
          + {m.settings_declutter_add()}
        </button>
      </div>

      {unsupported && (
        <p className="settings-alert" role="status">
          {m.settings_declutter_unsupported()}
        </p>
      )}
      {!unsupported && snapshot && !snapshot.persisted && (
        <p className="settings-alert" role="status">
          {m.settings_declutter_not_persisted()}
        </p>
      )}
      {notice && (
        <p className="settings-alert settings-notice" role="status">
          {notice}
        </p>
      )}
      {error && (
        <p className="settings-alert" role="alert">
          {error}
        </p>
      )}

      {!loading && !unsupported && rules.length === 0 && (
        <p className="group-note declutter-empty">
          {m.settings_declutter_empty()}
        </p>
      )}

      {rules.length > 0 && (
        <div className="declutter-rule-list" role="list">
          {rules.map((rule, index) => {
            const warning = ruleWarning(rule);
            return (
              <div
                key={rule.id}
                className={`setting-row declutter-rule-row${rule.enabled ? "" : " is-disabled"}`}
                role="listitem"
              >
                <Switch
                  checked={rule.enabled}
                  disabled={!canEdit}
                  aria-label={m.settings_declutter_toggle_label({
                    pattern: rule.pattern,
                  })}
                  onCheckedChange={(checked) => toggleRule(rule, checked)}
                />
                <div className="declutter-rule-summary">
                  <div className="declutter-rule-main">
                    <span className="tag">{matchKindLabel(rule.match_kind)}</span>
                    <strong className="declutter-rule-pattern">
                      {rule.pattern}
                    </strong>
                    <span className="declutter-arrow" aria-hidden="true">
                      →
                    </span>
                    <span className="tag">{actionLabel(rule)}</span>
                    <span className="tag">{accountLabel(rule.account)}</span>
                    {warning && <span className="tag warn">{warning}</span>}
                  </div>
                </div>
                <div className="declutter-rule-actions">
                  <button
                    type="button"
                    className="text-button"
                    disabled={!canEdit || index === 0}
                    onClick={() => moveRule(index, -1)}
                  >
                    {m.settings_declutter_move_up()}
                  </button>
                  <button
                    type="button"
                    className="text-button"
                    disabled={!canEdit || index === rules.length - 1}
                    onClick={() => moveRule(index, 1)}
                  >
                    {m.settings_declutter_move_down()}
                  </button>
                  <button
                    type="button"
                    className="text-button"
                    disabled={!canEdit}
                    onClick={() => setDialogState({ mode: "edit", rule })}
                  >
                    {m.settings_declutter_edit()}
                  </button>
                  <button
                    type="button"
                    className="text-button danger"
                    disabled={!canEdit}
                    onClick={() => deleteRule(rule.id)}
                  >
                    {m.settings_declutter_delete()}
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {dialogState && (
        <RuleEditorDialog
          host={host}
          accounts={accounts}
          rule={dialogState.mode === "edit" ? dialogState.rule : null}
          initialSnapshot={snapshot}
          foldersByAccount={foldersByAccount}
          onSaved={(updatedSnapshot) => {
            setSnapshot(updatedSnapshot);
            setNotice(null);
            setError(null);
          }}
          onClose={() => setDialogState(null)}
        />
      )}
    </div>
  );
}
