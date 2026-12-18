import type { UiSummary } from "../bridge/types";

export const DEFAULT_ROW_HEIGHT = 60;
export const COMPACT_ROW_HEIGHT = 52;
export const DEFAULT_GROUP_HEIGHT = 24;
export const DEFAULT_VIEWPORT_HEIGHT = 600;
export const DEFAULT_OVERSCAN = 4;
/**
 * Phase 3'B（P1-13）硬上限：无论信箱规模是 1,000 还是 100,000 封，
 * 同一时刻挂载在 DOM 中的 `.message-row` 严格不超过 40 个。
 */
export const MAX_MOUNTED_ROWS = 40;

export interface VirtualRowGeometry {
  readonly itemTop: number;
  readonly itemBottom: number;
  readonly groupHeaderTop: number | null;
}

export interface VirtualRowItem {
  readonly row: UiSummary;
  readonly localIndex: number;
  readonly globalIndex: number;
  readonly top: number;
  readonly bottom: number;
  readonly groupLabel: string | null;
  readonly groupHeaderTop: number | null;
}

export interface VirtualListLayout {
  readonly items: readonly VirtualRowItem[];
  readonly topSpacerPx: number;
  readonly bottomSpacerPx: number;
  readonly totalHeight: number;
  readonly visibleGlobalStart: number;
  readonly visibleGlobalEnd: number;
  readonly mountLocalStart: number;
  readonly mountLocalEnd: number;
  readonly mountGlobalStart: number;
  readonly mountGlobalEnd: number;
  getRowGeometry(localIndex: number): VirtualRowGeometry | null;
}

export interface VirtualLayoutInput {
  readonly rows: readonly UiSummary[];
  readonly windowStart: number;
  readonly total: number;
  readonly scrollTop: number;
  readonly viewportHeight: number;
  readonly rowHeight: number;
  readonly groupHeight: number;
  readonly overscan?: number;
  readonly dayOf: (sortAt: number) => string;
}

function lowerBound(values: readonly number[], target: number): number {
  let lo = 0;
  let hi = values.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (values[mid]! < target) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/**
 * 纯函数虚拟列表布局计算：将有界内存窗口 `[windowStart .. windowStart + rows.length)`
 * 映射到完整的 `total`（可达 100,000+）滚动坐标系，仅返回视口 + overscan 内
 * 至多 `MAX_MOUNTED_ROWS`（40）个待挂载项，零 DOM 读测量。
 */
export function computeVirtualLayout(input: VirtualLayoutInput): VirtualListLayout {
  const {
    rows,
    windowStart,
    total,
    scrollTop,
    dayOf,
  } = input;
  const rowHeight = Math.max(1, input.rowHeight || DEFAULT_ROW_HEIGHT);
  const groupHeight = Math.max(0, input.groupHeight ?? DEFAULT_GROUP_HEIGHT);
  const viewportHeight = Math.max(1, input.viewportHeight || DEFAULT_VIEWPORT_HEIGHT);
  const overscan = Math.max(0, input.overscan ?? DEFAULT_OVERSCAN);
  const safeScrollTop = Math.max(0, scrollTop);
  const count = rows.length;
  const effectiveTotal = Math.max(total, windowStart + count);

  if (count === 0) {
    const totalHeight = effectiveTotal > 0 ? effectiveTotal * rowHeight + groupHeight : 0;
    const visibleGlobalStart = Math.min(
      Math.max(0, effectiveTotal - 1),
      Math.floor(safeScrollTop / rowHeight),
    );
    const visibleGlobalEnd = Math.min(
      effectiveTotal,
      Math.ceil((safeScrollTop + viewportHeight) / rowHeight),
    );
    return {
      items: [],
      topSpacerPx: 0,
      bottomSpacerPx: totalHeight,
      totalHeight,
      visibleGlobalStart,
      visibleGlobalEnd,
      mountLocalStart: 0,
      mountLocalEnd: 0,
      mountGlobalStart: windowStart,
      mountGlobalEnd: windowStart,
      getRowGeometry: () => null,
    };
  }

  // `windowStart` 之前未加载行的估算前缀高度（含顶部首个日期分组头）。
  const prefixHeight =
    windowStart > 0 ? windowStart * rowHeight + groupHeight : 0;

  const rowTops = new Array<number>(count);
  const rowBottoms = new Array<number>(count);
  const groupLabels = new Array<string | null>(count);
  const groupHeaderTops = new Array<number | null>(count);

  let cursorY = prefixHeight;
  let prevDay: string | null = null;
  for (let i = 0; i < count; i++) {
    const label = dayOf(rows[i]!.sort_at);
    const needsHeader = (i === 0 && windowStart === 0) || (i > 0 && label !== prevDay);
    prevDay = label;
    if (needsHeader) {
      groupLabels[i] = label;
      groupHeaderTops[i] = cursorY;
      cursorY += groupHeight;
    } else {
      groupLabels[i] = null;
      groupHeaderTops[i] = null;
    }
    rowTops[i] = cursorY;
    cursorY += rowHeight;
    rowBottoms[i] = cursorY;
  }

  const windowEndPx = cursorY;
  const remainingBelow = Math.max(0, effectiveTotal - (windowStart + count));
  const suffixHeight = remainingBelow * rowHeight;
  const totalHeight = windowEndPx + suffixHeight;

  const viewTop = safeScrollTop;
  const viewBottom = safeScrollTop + viewportHeight;

  let localVisibleStart: number;
  let localVisibleEnd: number;
  let visibleGlobalStart: number;
  let visibleGlobalEnd: number;

  if (viewBottom <= prefixHeight) {
    // 滚动位置完全落在当前加载窗口之上（用户大幅向上拖拽滚动条）。
    visibleGlobalStart = Math.max(0, Math.floor(viewTop / rowHeight));
    visibleGlobalEnd = Math.min(effectiveTotal, Math.ceil(viewBottom / rowHeight));
    localVisibleStart = 0;
    localVisibleEnd = 0;
  } else if (viewTop >= windowEndPx) {
    // 滚动位置完全落在当前加载窗口之下（用户大幅向下拖拽滚动条）。
    const extraStart = Math.floor((viewTop - windowEndPx) / rowHeight);
    const extraEnd = Math.ceil((viewBottom - windowEndPx) / rowHeight);
    visibleGlobalStart = Math.min(effectiveTotal, windowStart + count + extraStart);
    visibleGlobalEnd = Math.min(effectiveTotal, windowStart + count + extraEnd);
    localVisibleStart = count;
    localVisibleEnd = count;
  } else {
    // 视口与当前加载窗口有交集：二分查找精确边界。
    localVisibleStart = Math.min(count - 1, lowerBound(rowBottoms, viewTop + 1));
    localVisibleEnd = Math.min(count, lowerBound(rowTops, viewBottom));
    if (localVisibleEnd <= localVisibleStart) {
      localVisibleEnd = Math.min(count, localVisibleStart + 1);
    }
    visibleGlobalStart =
      viewTop < prefixHeight
        ? Math.max(0, Math.floor(viewTop / rowHeight))
        : windowStart + localVisibleStart;
    visibleGlobalEnd =
      viewBottom > windowEndPx
        ? Math.min(
            effectiveTotal,
            windowStart + count + Math.ceil((viewBottom - windowEndPx) / rowHeight),
          )
        : windowStart + localVisibleEnd;
  }

  let mountLocalStart = Math.max(0, localVisibleStart - overscan);
  let mountLocalEnd = Math.min(count, localVisibleEnd + overscan);

  // 当视口落在窗口边缘之外（正在加载跳转页）时，保留少量邻近行以防完全闪烁为空，且严格 ≤ MAX_MOUNTED_ROWS。
  if (mountLocalEnd <= mountLocalStart && count > 0) {
    if (localVisibleStart === 0) {
      mountLocalStart = 0;
      mountLocalEnd = Math.min(count, overscan + 1);
    } else {
      mountLocalEnd = count;
      mountLocalStart = Math.max(0, count - (overscan + 1));
    }
  }

  // 硬封顶：无论容器多高，挂载的 `.message-row` 数量绝不超过 MAX_MOUNTED_ROWS（40）。
  if (mountLocalEnd - mountLocalStart > MAX_MOUNTED_ROWS) {
    const center = Math.floor((localVisibleStart + localVisibleEnd) / 2);
    const half = Math.floor(MAX_MOUNTED_ROWS / 2);
    mountLocalStart = Math.max(0, Math.min(count - MAX_MOUNTED_ROWS, center - half));
    mountLocalEnd = Math.min(count, mountLocalStart + MAX_MOUNTED_ROWS);
  }

  const items: VirtualRowItem[] = [];
  for (let i = mountLocalStart; i < mountLocalEnd; i++) {
    items.push({
      row: rows[i]!,
      localIndex: i,
      globalIndex: windowStart + i,
      top: rowTops[i]!,
      bottom: rowBottoms[i]!,
      groupLabel: groupLabels[i]!,
      groupHeaderTop: groupHeaderTops[i]!,
    });
  }

  const firstItem = items[0];
  const lastItem = items.at(-1);
  const topSpacerPx = firstItem
    ? (firstItem.groupHeaderTop ?? firstItem.top)
    : prefixHeight;
  const bottomSpacerPx = lastItem
    ? Math.max(0, totalHeight - lastItem.bottom)
    : Math.max(0, totalHeight - topSpacerPx);

  return {
    items,
    topSpacerPx,
    bottomSpacerPx,
    totalHeight,
    visibleGlobalStart,
    visibleGlobalEnd,
    mountLocalStart,
    mountLocalEnd,
    mountGlobalStart: windowStart + mountLocalStart,
    mountGlobalEnd: windowStart + mountLocalEnd,
    getRowGeometry(localIndex: number): VirtualRowGeometry | null {
      if (localIndex < 0 || localIndex >= count) return null;
      return {
        itemTop: rowTops[localIndex]!,
        itemBottom: rowBottoms[localIndex]!,
        groupHeaderTop: groupHeaderTops[localIndex]!,
      };
    },
  };
}
