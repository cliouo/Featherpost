import { m } from "@featherpost/i18n/messages";

import { Icon } from "./app/Icon";
import { PopoverSkeleton, preloadable } from "./app/preloadable";
import { useUiLocale } from "./i18n";
import type { MailboxQuery } from "./mailbox/types";
import type {
  SearchFilterDraft,
  SearchFilterMeta,
  SearchScopeContext,
  SearchScopeTier,
} from "./searchFilters";
import { StudioPopover } from "./ui/Popover";
import { StudioTooltip } from "./ui/Tooltip";

const PreloadableSearchFilterForm = preloadable(
  () => import("./SearchFilterForm").then((mod) => mod.SearchFilterForm),
  { fallback: () => <PopoverSkeleton /> },
);

export function preloadSearchFilterForm(): Promise<unknown> {
  return PreloadableSearchFilterForm.preload();
}

export interface SearchFilterPopoverProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Applied search query (when currently in search scope). */
  appliedQuery?: MailboxQuery;
  /** Applied frontend-only search metadata. */
  appliedMeta?: SearchFilterMeta;
  /** Active scope tier synchronized with the topbar Choice. */
  scopeTier: SearchScopeTier;
  /** Base mailbox context for resolving 3-tier scope options. */
  scopeContext: SearchScopeContext;
  /** Human-readable scope tooltips keyed by tier. */
  scopeHints?: Partial<Record<SearchScopeTier, string>>;
  /** Count of active structured filters shown on the trigger badge. */
  activeCount: number;
  /** Suppress focus return to trigger when closing to hand off to a confirm dialog. */
  focusHandoff?: boolean;
  /** Called only when the user clicks Apply with a valid draft. */
  onApply: (draft: SearchFilterDraft) => void;
  container?: HTMLElement | null;
}

export function SearchFilterPopover({
  open,
  onOpenChange,
  appliedQuery,
  appliedMeta,
  scopeTier,
  scopeContext,
  scopeHints,
  activeCount,
  focusHandoff = false,
  onApply,
  container,
}: SearchFilterPopoverProps) {
  useUiLocale();
  const triggerLabel =
    activeCount > 0
      ? m.studio_search_filter_open_active({ count: activeCount })
      : m.studio_search_filter_open();

  return (
    <StudioPopover
      open={open}
      onOpenChange={onOpenChange}
      align="end"
      side="bottom"
      sideOffset={8}
      collisionPadding={12}
      contentClassName="search-filter-popover"
      title={m.studio_search_filter_title()}
      finalFocus={focusHandoff ? "none" : undefined}
      container={container}
      trigger={
        <StudioTooltip
          label={triggerLabel}
          roleType="label"
          side="bottom"
          suppress={open}
        >
          <button
            type="button"
            className={`search-filter-trigger${activeCount > 0 ? " is-active" : ""}`}
            data-tauri-drag-region="false"
            aria-label={triggerLabel}
            onPointerEnter={() => void PreloadableSearchFilterForm.preload()}
            onFocus={() => void PreloadableSearchFilterForm.preload()}
          >
            <Icon name="sliders" />
            {activeCount > 0 && (
              <span className="search-filter-badge" aria-hidden="true">
                {activeCount}
              </span>
            )}
          </button>
        </StudioTooltip>
      }
    >
      {open ? (
        <PreloadableSearchFilterForm
          onOpenChange={onOpenChange}
          appliedQuery={appliedQuery}
          appliedMeta={appliedMeta}
          scopeTier={scopeTier}
          scopeContext={scopeContext}
          scopeHints={scopeHints}
          onApply={onApply}
        />
      ) : null}
    </StudioPopover>
  );
}
