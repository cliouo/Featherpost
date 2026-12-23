import { m } from "@featherpost/i18n/messages";
import {
  forwardRef,
  useCallback,
  useEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
} from "react";

import { Icon } from "./app/Icon";
import { shallowEqual, useStore } from "./host/hooks";
import { useUiLocale } from "./i18n";
import type { MailboxController } from "./mailbox/controller";
import type { MailboxQuery, Scope } from "./mailbox/types";
import { applySearchQuery, scopeContext, searchMail, type FolderNode } from "./navigation";
import { SearchFilterPopover } from "./SearchFilterPopover";
import {
  activeFilterCount,
  availableScopeTiers,
  defaultScopeTier,
  hasActiveSearch,
  scopeFieldsForTier,
  scopeTierFromQuery,
  toMailboxQuery,
  type SearchFilterDraft,
  type SearchFilterMeta,
  type SearchScopeContext,
  type SearchScopeTier,
} from "./searchFilters";
import { Choice } from "./settings/Choice";
import { ShortcutKeys } from "./ShortcutKeys";
import { STUDIO_SHORTCUT_KEYS } from "./shortcuts";
import { StudioTooltip } from "./ui/Tooltip";

export interface SearchBarHandle {
  focus(): void;
  openFilters(): void;
  searchInFolder(folder: FolderNode["folder"]): void;
  search(text: string, all?: boolean): void;
  findFromSender(address: string): void;
  runPaletteMailSearch(query: string): void;
}

export interface SearchBarProps {
  mailbox: MailboxController;
  openMailbox: (action: () => void) => Promise<boolean>;
}

/**
 * Isolated topbar mail search form + scope picker + filter popover.
 *
 * Keeps keystroke state (`search`, `scopeTier`, `filtersOpen`) local so typing in the search bar
 * NEVER re-renders root `Studio`, `Workspace`, the message list, or `ReadingPane`.
 */
export const SearchBar = forwardRef<SearchBarHandle, SearchBarProps>(
  function SearchBar({ mailbox, openMailbox }, ref) {
    useUiLocale();
    const { scope } = useStore(
      mailbox.store,
      (s) => ({
        scope: s.scope,
        folders: s.folders,
        foldersVersion: s.foldersVersion,
        profiles: s.profiles,
      }),
      shallowEqual,
    );

    const [search, setSearch] = useState("");
    const [searchScope, setSearchScope] = useState<Scope>(scope);
    const [scopeTier, setScopeTier] = useState<SearchScopeTier>(() => {
      const ctx = scopeContext(mailbox, scope);
      return defaultScopeTier({
        account: ctx.account,
        accounts: ctx.accounts,
        folderName: ctx.folderName,
      });
    });
    const [filtersOpen, setFiltersOpen] = useState(false);
    const [filterFocusHandoff, setFilterFocusHandoff] = useState(false);
    const searchInput = useRef<HTMLInputElement>(null);

    const searchContext = scopeContext(mailbox, searchScope);
    const searchScopeContext: SearchScopeContext = useMemo(
      () => ({
        account: searchContext.account,
        accounts: searchContext.accounts,
        folderName: searchContext.folderName,
      }),
      [searchContext.account, searchContext.accounts, searchContext.folderName],
    );
    const availableTiers = availableScopeTiers(searchScopeContext);
    const effectiveScopeTier: SearchScopeTier = availableTiers.includes(scopeTier)
      ? scopeTier
      : defaultScopeTier(searchScopeContext);

    const appliedSearchQuery = scope.kind === "search" ? scope.query : undefined;
    const appliedSearchMeta = scope.kind === "search" ? scope.meta : undefined;
    const searchText = appliedSearchQuery?.query ?? "";
    const isSearching = scope.kind === "search" && hasActiveSearch(scope.query);
    const filterCount = activeFilterCount(appliedSearchQuery);

    useEffect(() => {
      setSearch(searchText);
    }, [searchText]);

    useEffect(() => {
      if (scope.kind !== "search") {
        setSearchScope(scope);
        const nextCtx = scopeContext(mailbox, scope);
        setScopeTier(
          defaultScopeTier({
            account: nextCtx.account,
            accounts: nextCtx.accounts,
            folderName: nextCtx.folderName,
          }),
        );
      } else {
        setScopeTier(scopeTierFromQuery(scope.query, searchScopeContext));
      }
    }, [scope, mailbox, searchScopeContext]);

    const buildPreservedSearch = useCallback(
      (
        keyword: string,
        tier: SearchScopeTier,
      ): { query: MailboxQuery; meta?: SearchFilterMeta } => {
        const currentScope = mailbox.store.getSnapshot().scope;
        const existing =
          currentScope.kind === "search" ? currentScope.query : undefined;
        const existingMeta =
          currentScope.kind === "search" ? currentScope.meta : undefined;
        const scopeFields = scopeFieldsForTier(tier, searchScopeContext);
        const nextQuery: MailboxQuery = { ...scopeFields };
        const trimmed = keyword.trim();
        if (trimmed) nextQuery.query = trimmed;
        if (existing) {
          if (existing.from) nextQuery.from = existing.from;
          if (existing.to) nextQuery.to = existing.to;
          if (existing.subject) nextQuery.subject = existing.subject;
          if (existing.seen !== undefined) nextQuery.seen = existing.seen;
          if (existing.flagged !== undefined) nextQuery.flagged = existing.flagged;
          if (existing.has_attachments !== undefined) {
            nextQuery.has_attachments = existing.has_attachments;
          }
          if (existing.since !== undefined) nextQuery.since = existing.since;
          if (existing.until !== undefined) nextQuery.until = existing.until;
        }
        return existingMeta
          ? { query: nextQuery, meta: existingMeta }
          : { query: nextQuery };
      },
      [mailbox, searchScopeContext],
    );

    const latestRef = useRef({
      effectiveScopeTier,
      searchScope,
      buildPreservedSearch,
      openMailbox,
    });
    latestRef.current = {
      effectiveScopeTier,
      searchScope,
      buildPreservedSearch,
      openMailbox,
    };

    const handleFiltersOpenChange = useCallback((next: boolean) => {
      if (next) setFilterFocusHandoff(false);
      setFiltersOpen(next);
    }, []);

    const applyFilterDraft = useCallback(
      (draft: SearchFilterDraft) => {
        setFilterFocusHandoff(true);
        setFiltersOpen(false);
        void openMailbox(() => {
          const result = toMailboxQuery(draft, search, searchScopeContext);
          setScopeTier(draft.scope);
          applySearchQuery(mailbox, result.query, result.meta);
        });
      },
      [mailbox, openMailbox, search, searchScopeContext],
    );

    useImperativeHandle(
      ref,
      () => ({
        focus() {
          searchInput.current?.focus();
          searchInput.current?.select();
        },
        openFilters() {
          setFilterFocusHandoff(false);
          setFiltersOpen(true);
        },
        searchInFolder(folder) {
          void latestRef.current.openMailbox(() => {
            mailbox.selectFolder(folder);
            setScopeTier("folder");
            searchInput.current?.focus();
            searchInput.current?.select();
          });
        },
        search(text, all = false) {
          setFilterFocusHandoff(true);
          setFiltersOpen(false);
          void latestRef.current.openMailbox(() => {
            const nextTier: SearchScopeTier = all
              ? "all"
              : latestRef.current.effectiveScopeTier;
            setScopeTier(nextTier);
            setSearch(text);
            searchMail(mailbox, text, nextTier, latestRef.current.searchScope);
          });
        },
        findFromSender(address) {
          setFilterFocusHandoff(true);
          setFiltersOpen(false);
          void latestRef.current.openMailbox(() => {
            setScopeTier("all");
            setSearch("");
            applySearchQuery(mailbox, { from: address });
          });
        },
        runPaletteMailSearch(query) {
          setFilterFocusHandoff(true);
          setFiltersOpen(false);
          void latestRef.current.openMailbox(() => {
            setSearch(query);
            const next = latestRef.current.buildPreservedSearch(
              query,
              latestRef.current.effectiveScopeTier,
            );
            applySearchQuery(mailbox, next.query, next.meta);
          });
        },
      }),
      [mailbox],
    );

    return (
      <form
        className="studio-search"
        role="search"
        onSubmit={(e) => {
          e.preventDefault();
          setFilterFocusHandoff(true);
          setFiltersOpen(false);
          void openMailbox(() => {
            const next = buildPreservedSearch(search, effectiveScopeTier);
            applySearchQuery(mailbox, next.query, next.meta);
          });
        }}
      >
        <Icon name="search" />
        <input
          ref={searchInput}
          data-mail-search
          aria-label={m.studio_search_label()}
          placeholder={m.studio_search_label()}
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        <Choice
          aria-label={m.studio_search_scope_label()}
          value={effectiveScopeTier}
          onValueChange={(value) => {
            const nextTier = value as SearchScopeTier;
            if (isSearching || search.trim()) {
              setFilterFocusHandoff(true);
              setFiltersOpen(false);
              void openMailbox(() => {
                setScopeTier(nextTier);
                const next = buildPreservedSearch(search, nextTier);
                applySearchQuery(mailbox, next.query, next.meta);
              });
            } else {
              setScopeTier(nextTier);
            }
          }}
        >
          {availableTiers.includes("folder") && (
            <option value="folder">{searchContext.label}</option>
          )}
          {availableTiers.includes("account") && searchContext.account && (
            <option value="account">
              {m.studio_search_scope_account({
                account: mailbox.label(searchContext.account),
              })}
            </option>
          )}
          {availableTiers.includes("group") && (
            <option value="group">
              {m.studio_search_scope_group({
                group: searchContext.group ?? m.studio_scope_selected_group(),
              })}
            </option>
          )}
          <option value="all">{m.studio_search_scope_all()}</option>
        </Choice>
        <SearchFilterPopover
          open={filtersOpen}
          onOpenChange={handleFiltersOpenChange}
          appliedQuery={appliedSearchQuery}
          appliedMeta={appliedSearchMeta}
          scopeTier={effectiveScopeTier}
          scopeContext={searchScopeContext}
          scopeHints={{
            folder: searchContext.label,
            account: searchContext.account
              ? mailbox.label(searchContext.account)
              : undefined,
            group: searchContext.group ?? m.studio_scope_selected_group(),
            all: m.studio_search_scope_all(),
          }}
          activeCount={filterCount}
          focusHandoff={filterFocusHandoff}
          onApply={applyFilterDraft}
        />
        {isSearching ? (
          <StudioTooltip
            label={m.studio_search_clear()}
            roleType="label"
            side="bottom"
          >
            <button
              type="button"
              aria-label={m.studio_search_clear()}
              onClick={() => {
                setFilterFocusHandoff(true);
                setFiltersOpen(false);
                void openMailbox(() => {
                  setSearch("");
                  if (mailbox.store.getSnapshot().scope.kind === "search") {
                    mailbox.exitSearch();
                  }
                });
              }}
            >
              ×
            </button>
          </StudioTooltip>
        ) : (
          <ShortcutKeys
            shortcut={STUDIO_SHORTCUT_KEYS.focusSearch}
            variant="inline"
          />
        )}
      </form>
    );
  },
);
