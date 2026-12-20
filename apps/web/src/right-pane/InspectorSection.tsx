import { useCallback, useState, type MouseEvent, type ReactNode } from "react";
import { Collapsible } from "../components/Collapsible";
import { ContextMenu, type ContextMenuItem } from "../components/ContextMenu";
import { Icon } from "../components/icons";
import { isSectionCollapsed, setSectionCollapsed, useRightPanePrefs, type RightPaneSection } from "./rightPanePrefs";

/** 件数ピル・操作ボタン付きの折りたたみセクション。開閉は `Collapsible` で滑らかに切り替え、既定では `rightPanePrefs` に永続化する。 */
export function InspectorSection({
  section,
  title,
  count,
  action,
  collapsed: controlledCollapsed,
  onToggle,
  children,
}: {
  section: RightPaneSection;
  title: string;
  count?: number;
  action?: ReactNode;
  collapsed?: boolean;
  onToggle?: () => void;
  children: ReactNode;
}) {
  const prefs = useRightPanePrefs();
  const collapsed = controlledCollapsed ?? isSectionCollapsed(prefs, section);
  const toggle = onToggle ?? (() => setSectionCollapsed(section, !collapsed));
  const bodyId = `nx-ri-section-${section}`;
  return (
    <section className="nx-ri-section" data-section={section} data-collapsed={collapsed ? "true" : "false"}>
      <header className="nx-ri-section-header">
        <button
          type="button"
          className="nx-ri-section-toggle"
          aria-expanded={!collapsed}
          aria-controls={bodyId}
          onClick={toggle}
        >
          <span className="nx-collapsible-chevron" data-open={collapsed ? "false" : "true"}>
            <Icon name="chevronRight" />
          </span>
          <span className="nx-ri-section-title">{title}</span>
          {count !== undefined && <span className="nx-ri-pill">{count}</span>}
        </button>
        {action}
      </header>
      <Collapsible open={!collapsed} id={bodyId}>
        <div className="nx-ri-section-body">{children}</div>
      </Collapsible>
    </section>
  );
}

interface MenuState {
  x: number;
  y: number;
  items: ContextMenuItem[];
  returnFocusTo: HTMLElement | null;
}

/** 行の右クリックと `⋯` ボタンの双方から同じ `ContextMenu` を開くための状態。 */
export function useRowMenu() {
  const [menu, setMenu] = useState<MenuState | null>(null);
  const close = useCallback(() => setMenu(null), []);
  const openAt = (event: MouseEvent<HTMLElement>, items: ContextMenuItem[]) => {
    event.preventDefault();
    const target = event.currentTarget;
    if (event.type === "contextmenu") {
      setMenu({ x: event.clientX, y: event.clientY, items, returnFocusTo: target });
      return;
    }
    const rect = target.getBoundingClientRect();
    setMenu({ x: rect.left, y: rect.bottom, items, returnFocusTo: target });
  };
  const element = (
    <ContextMenu
      open={menu !== null}
      x={menu?.x ?? 0}
      y={menu?.y ?? 0}
      items={menu?.items ?? []}
      onClose={close}
      returnFocusTo={menu?.returnFocusTo}
    />
  );
  return { openAt, close, element };
}

export function RowMenuButton({ label, onOpen }: { label: string; onOpen: (event: MouseEvent<HTMLElement>) => void }) {
  return (
    <button type="button" className="nx-ri-icon-button nx-ri-reveal" aria-label={label} title={label} onClick={onOpen}>
      <Icon name="moreHorizontal" />
    </button>
  );
}

export function InspectorError({ error }: { error: string | null }) {
  return error ? (
    <p className="nx-ri-error" role="alert">
      {error}
    </p>
  ) : null;
}
