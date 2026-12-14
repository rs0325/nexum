import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Icon, type IconName } from "./icons";
import "./context-menu.css";

export interface ContextMenuSeparator {
  type: "separator";
  id?: string;
}

export interface ContextMenuActionItem {
  type?: "item";
  id: string;
  label: string;
  icon?: IconName;
  danger?: boolean;
  disabled?: boolean;
  onSelect?: () => void;
  children?: ContextMenuItem[];
}

export type ContextMenuItem = ContextMenuSeparator | ContextMenuActionItem;

export interface ContextMenuProps {
  open: boolean;
  x: number;
  y: number;
  items: ContextMenuItem[];
  onClose: () => void;
  ariaLabel?: string;
  returnFocusTo?: HTMLElement | null;
}

const VIEWPORT_EDGE_PX = 8;

interface FlatMenuRow {
  kind: "item" | "separator";
  id: string;
  item?: ContextMenuActionItem;
  parentId?: string;
}

function isSeparator(entry: ContextMenuItem): entry is ContextMenuSeparator {
  return entry.type === "separator";
}

function clampPosition(
  x: number,
  y: number,
  width: number,
  height: number,
  viewportWidth: number,
  viewportHeight: number,
): { left: number; top: number } {
  const maxLeft = Math.max(VIEWPORT_EDGE_PX, viewportWidth - width - VIEWPORT_EDGE_PX);
  const maxTop = Math.max(VIEWPORT_EDGE_PX, viewportHeight - height - VIEWPORT_EDGE_PX);
  const left = Math.min(Math.max(VIEWPORT_EDGE_PX, x), maxLeft);
  const top = Math.min(Math.max(VIEWPORT_EDGE_PX, y), maxTop);
  return { left, top };
}

export function ContextMenu({
  open,
  x,
  y,
  items,
  onClose,
  ariaLabel = "Context menu",
  returnFocusTo,
}: ContextMenuProps) {
  const menuRef = useRef<HTMLDivElement | null>(null);
  const itemRefs = useRef<Map<string, HTMLButtonElement>>(new Map());
  const [expandedIds, setExpandedIds] = useState<Set<string>>(() => new Set());
  const [activeId, setActiveId] = useState<string | null>(null);
  const [pos, setPos] = useState<{ left: number; top: number }>({ left: x, top: y });

  const flatRows = useMemo<FlatMenuRow[]>(() => {
    const rows: FlatMenuRow[] = [];
    items.forEach((entry, idx) => {
      if (isSeparator(entry)) {
        rows.push({ kind: "separator", id: entry.id ?? `sep-${idx}` });
        return;
      }
      rows.push({ kind: "item", id: entry.id, item: entry });
      if (entry.children && entry.children.length > 0 && expandedIds.has(entry.id)) {
        entry.children.forEach((child, childIdx) => {
          if (isSeparator(child)) {
            rows.push({
              kind: "separator",
              id: child.id ?? `${entry.id}-sep-${childIdx}`,
              parentId: entry.id,
            });
          } else {
            rows.push({
              kind: "item",
              id: child.id,
              item: child,
              parentId: entry.id,
            });
          }
        });
      }
    });
    return rows;
  }, [items, expandedIds]);

  const topLevelNavigableIds = useMemo(
    () =>
      items
        .filter((entry): entry is ContextMenuActionItem => !isSeparator(entry) && !entry.disabled)
        .map((entry) => entry.id),
    [items],
  );

  const navigableIds = useMemo(
    () =>
      flatRows
        .filter((row) => row.kind === "item" && row.item && !row.item.disabled)
        .map((row) => row.id),
    [flatRows],
  );

  useEffect(() => {
    setExpandedIds(new Set());
    if (!open) {
      setActiveId(null);
      return;
    }
    const firstId = topLevelNavigableIds[0] ?? null;
    setActiveId(firstId);
    if (firstId) {
      itemRefs.current.get(firstId)?.focus();
    } else {
      menuRef.current?.focus();
    }
  }, [open, x, y, items, topLevelNavigableIds]);

  useEffect(() => {
    if (!open) return;
    if (activeId !== null && !navigableIds.includes(activeId)) {
      const nextId = navigableIds[0] ?? null;
      setActiveId(nextId);
      if (nextId) {
        itemRefs.current.get(nextId)?.focus();
      } else {
        menuRef.current?.focus();
      }
    }
  }, [open, activeId, navigableIds]);

  useLayoutEffect(() => {
    if (!open) return;
    const el = menuRef.current;
    const vw = window.visualViewport?.width ?? window.innerWidth;
    const vh = window.visualViewport?.height ?? window.innerHeight;
    const rect = el?.getBoundingClientRect();
    const width = rect && rect.width > 0 ? rect.width : 220;
    const height = rect && rect.height > 0 ? rect.height : 160;
    setPos(clampPosition(x, y, width, height, vw, vh));
  }, [open, x, y, flatRows.length]);

  useEffect(() => {
    if (!open) return;
    const handlePointerDown = (event: MouseEvent) => {
      if (
        menuRef.current &&
        (!(event.target instanceof Node) || !menuRef.current.contains(event.target))
      ) {
        onClose();
      }
    };
    const handleScroll = (event: Event) => {
      if (
        menuRef.current &&
        event.target instanceof Node &&
        menuRef.current.contains(event.target)
      ) {
        return;
      }
      onClose();
    };
    const handleResize = () => onClose();
    const handleDocumentKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        onClose();
        returnFocusTo?.focus?.();
        return;
      }
      if (event.key === "Tab") {
        onClose();
      }
    };

    document.addEventListener("mousedown", handlePointerDown, true);
    document.addEventListener("keydown", handleDocumentKeyDown, true);
    window.addEventListener("scroll", handleScroll, true);
    window.addEventListener("resize", handleResize);
    return () => {
      document.removeEventListener("mousedown", handlePointerDown, true);
      document.removeEventListener("keydown", handleDocumentKeyDown, true);
      window.removeEventListener("scroll", handleScroll, true);
      window.removeEventListener("resize", handleResize);
    };
  }, [open, onClose, returnFocusTo]);

  if (!open) return null;

  const focusById = (id: string | null) => {
    setActiveId(id);
    if (id) {
      itemRefs.current.get(id)?.focus();
    }
  };

  const activateItem = (item: ContextMenuActionItem) => {
    if (item.disabled) return;
    if (item.children && item.children.length > 0) {
      setExpandedIds((prev) => {
        const next = new Set(prev);
        if (next.has(item.id)) {
          next.delete(item.id);
        } else {
          next.add(item.id);
        }
        return next;
      });
      return;
    }
    onClose();
    item.onSelect?.();
  };

  const handleKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (navigableIds.length === 0) return;

    const currentIdx = activeId ? navigableIds.indexOf(activeId) : -1;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      const nextIdx = currentIdx < 0 ? 0 : (currentIdx + 1) % navigableIds.length;
      focusById(navigableIds[nextIdx]);
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      const nextIdx =
        currentIdx <= 0 ? navigableIds.length - 1 : (currentIdx - 1) % navigableIds.length;
      focusById(navigableIds[nextIdx]);
    } else if (event.key === "ArrowRight") {
      const targetRow = flatRows.find((r) => r.kind === "item" && r.id === activeId);
      if (targetRow?.item?.children && targetRow.item.children.length > 0) {
        event.preventDefault();
        const targetId = targetRow.item.id;
        setExpandedIds((prev) => {
          if (prev.has(targetId)) return prev;
          const next = new Set(prev);
          next.add(targetId);
          return next;
        });
      }
    } else if (event.key === "ArrowLeft") {
      const targetRow = flatRows.find((r) => r.kind === "item" && r.id === activeId);
      if (targetRow?.parentId) {
        event.preventDefault();
        const parentId = targetRow.parentId;
        setExpandedIds((prev) => {
          if (!prev.has(parentId)) return prev;
          const next = new Set(prev);
          next.delete(parentId);
          return next;
        });
        focusById(parentId);
      } else if (
        targetRow?.item?.children &&
        targetRow.item.children.length > 0 &&
        expandedIds.has(targetRow.item.id)
      ) {
        event.preventDefault();
        const targetId = targetRow.item.id;
        setExpandedIds((prev) => {
          if (!prev.has(targetId)) return prev;
          const next = new Set(prev);
          next.delete(targetId);
          return next;
        });
      }
    } else if (event.key === "Home") {
      event.preventDefault();
      focusById(navigableIds[0]);
    } else if (event.key === "End") {
      event.preventDefault();
      focusById(navigableIds[navigableIds.length - 1]);
    } else if (event.key === "Enter" || event.key === " ") {
      const targetRow = flatRows.find((r) => r.kind === "item" && r.id === activeId);
      if (targetRow?.item) {
        event.preventDefault();
        activateItem(targetRow.item);
      }
    }
  };

  const renderItemButton = (item: ContextMenuActionItem) => {
    const hasChildren = Boolean(item.children && item.children.length > 0);
    const expanded = hasChildren && expandedIds.has(item.id);

    return (
      <button
        key={item.id}
        ref={(node) => {
          if (node) {
            itemRefs.current.set(item.id, node);
          } else {
            itemRefs.current.delete(item.id);
          }
        }}
        type="button"
        role="menuitem"
        disabled={item.disabled}
        aria-expanded={hasChildren ? expanded : undefined}
        data-active={activeId === item.id ? "true" : undefined}
        data-danger={item.danger ? "true" : undefined}
        className="nx-context-menu-item"
        onMouseEnter={() => {
          if (!item.disabled) setActiveId(item.id);
        }}
        onClick={() => activateItem(item)}
      >
        {item.icon && (
          <span className="nx-context-menu-icon">
            <Icon name={item.icon} />
          </span>
        )}
        <span className="nx-context-menu-label">{item.label}</span>
        {hasChildren && (
          <span className="nx-context-menu-chevron" data-expanded={expanded ? "true" : "false"}>
            <Icon name="chevronRight" />
          </span>
        )}
      </button>
    );
  };

  return createPortal(
    <div
      ref={menuRef}
      role="menu"
      tabIndex={-1}
      aria-label={ariaLabel}
      className="nx-context-menu"
      style={{ left: `${pos.left}px`, top: `${pos.top}px` }}
      onKeyDown={handleKeyDown}
    >
      {items.map((entry, idx) => {
        if (isSeparator(entry)) {
          return (
            <div
              key={entry.id ?? `sep-${idx}`}
              role="separator"
              className="nx-context-menu-separator"
            />
          );
        }
        const hasChildren = Boolean(entry.children && entry.children.length > 0);
        const expanded = hasChildren && expandedIds.has(entry.id);
        return (
          <div key={entry.id}>
            {renderItemButton(entry)}
            {expanded && entry.children && (
              <div className="nx-context-menu-submenu" role="group">
                {entry.children.map((child, childIdx) =>
                  isSeparator(child) ? (
                    <div
                      key={child.id ?? `${entry.id}-sep-${childIdx}`}
                      role="separator"
                      className="nx-context-menu-separator"
                    />
                  ) : (
                    renderItemButton(child)
                  ),
                )}
              </div>
            )}
          </div>
        );
      })}
    </div>,
    document.body,
  );
}
