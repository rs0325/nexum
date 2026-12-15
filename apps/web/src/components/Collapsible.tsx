import { type ReactNode, useLayoutEffect, useRef } from "react";
import "./collapsible.css";

export interface CollapsibleProps {
  open: boolean;
  children: ReactNode;
  className?: string;
  innerClassName?: string;
  id?: string;
}

/**
 * CSS Grid (`0fr` ⇄ `1fr`) + `opacity` + 遅延 `visibility` により
 * チカチカせず滑らかに開閉する共通折りたたみコンポーネント。
 *
 * 閉状態では `aria-hidden="true"` および `inert` を同期し、
 * キーボードフォーカスや支援技術が閉じた領域へ侵入しないようにする。
 */
export function Collapsible({
  open,
  children,
  className,
  innerClassName,
  id,
}: CollapsibleProps) {
  const rootRef = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    const el = rootRef.current;
    if (!el) return;
    el.inert = !open;
    if (!open) {
      el.setAttribute("inert", "");
    } else {
      el.removeAttribute("inert");
    }
  }, [open]);

  const rootClass = className ? `nx-collapsible ${className}` : "nx-collapsible";
  const innerClass = innerClassName
    ? `nx-collapsible-inner ${innerClassName}`
    : "nx-collapsible-inner";

  return (
    <div
      ref={rootRef}
      id={id}
      className={rootClass}
      data-open={open ? "true" : "false"}
      aria-hidden={open ? "false" : "true"}
    >
      <div className={innerClass}>{children}</div>
    </div>
  );
}
