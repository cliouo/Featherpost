import { m } from "@featherpost/i18n/messages";
import { useEffect } from "react";

import { useStore } from "../host/hooks";
import { useUiLocale } from "../i18n";
import { SectionSkeleton } from "../app/preloadable";
import { fullDate, isoDateTime, pluralRules, shortDate } from "../mailbox/format";
import { ComposeController } from "./controller";
import { Editor } from "./Editor";
import "./compose.css";

export { ComposeController, Editor };

function draftCount(count: number): string {
  return pluralRules().select(count) === "one"
    ? m.compose_drafts_count_one({ count })
    : m.compose_drafts_count_other({ count });
}

export function DraftsView({ controller }: { controller: ComposeController }) {
  useUiLocale();
  const state = useStore(controller.store);
  useEffect(() => {
    void controller.refresh();
  }, [controller]);
  const isLoading =
    state.drafts.length === 0 &&
    (state.loadingDrafts ||
      (state.online && !state.draftsLoaded && !state.error));
  const isOffline =
    !isLoading &&
    state.drafts.length === 0 &&
    !state.draftsLoaded &&
    !state.online &&
    !state.error;
  return (
    <section className="page drafts-page">
      <header className="compose-heading" data-tauri-drag-region="deep">
        <div className="compose-title">
          <h1>{m.compose_drafts_title()}</h1>
          <span className="compose-save">{draftCount(state.draftTotal)}</span>
        </div>
        <button
          className="text-button"
          disabled={state.loadingDrafts}
          onClick={() => void controller.refresh()}
        >
          {m.compose_drafts_refresh()}
        </button>
      </header>
      <div className="page-scroll">
        <div className="page-column">
          <p className="group-note">{m.compose_drafts_note()}</p>
          {state.error && (
            <div className="compose-notice error" role="alert">
              <span>{state.error}</span>
            </div>
          )}
          {isLoading ? (
            <SectionSkeleton />
          ) : isOffline ? (
            <div className="empty" role="status">
              <h2>{m.compose_error_offline_short()}</h2>
              <p>{m.compose_error_offline()}</p>
            </div>
          ) : state.drafts.length === 0 && !state.error ? (
            <div className="empty">
              <h2>{m.compose_drafts_empty_title()}</h2>
              <p>{m.compose_drafts_empty_body()}</p>
              <button
                className="primary-button"
                onClick={() => void controller.create()}
              >
                {m.compose_command_new()}
              </button>
            </div>
          ) : state.drafts.length > 0 ? (
            <div className="draft-list">
              {state.drafts.map((d) => (
                <button
                  key={d.id}
                  className="draft-row"
                  onClick={() => void controller.open(d.id)}
                >
                  <div>
                    <strong>{d.subject || m.compose_draft_no_subject()}</strong>
                    <span>
                      {d.to.join(", ") || m.compose_draft_no_recipients()} ·{" "}
                      {d.account}
                    </span>
                    <p>{d.snippet || m.compose_draft_empty()}</p>
                  </div>
                  <time
                    dateTime={isoDateTime(d.updated_at)}
                    title={fullDate(d.updated_at)}
                  >
                    {shortDate(d.updated_at)}
                  </time>
                </button>
              ))}
            </div>
          ) : null}
          {state.drafts.length < state.draftTotal && (
            <button
              className="text-button"
              onClick={() => void controller.moreDrafts()}
            >
              {m.compose_drafts_more()}
            </button>
          )}
        </div>
      </div>
    </section>
  );
}
