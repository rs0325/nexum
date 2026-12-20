import "../appearance/appearance.css";
import { useEffect, useRef, useState, type CSSProperties, type KeyboardEvent, type PointerEvent } from "react";
import { useTranslation } from "react-i18next";
import {
  resetBackgroundTransform,
  setBackgroundFit,
  setBackgroundPosition,
  setBackgroundScale,
} from "../appearance/appearanceActions";
import {
  DEFAULT_BACKGROUND_FIT,
  DEFAULT_BACKGROUND_POSITION,
  DEFAULT_BACKGROUND_SCALE,
  MAX_BACKGROUND_SCALE,
  MIN_BACKGROUND_SCALE,
  buildBackgroundImageStyle,
  effectiveBackgroundScale,
  getAppearanceSettings,
  useAppearanceSettings,
  useSlotBackgroundUrl,
  type BackgroundFit,
  type BackgroundSlot,
} from "../appearance/appearanceStore";

const ZOOM_STEP = 0.1;
const FITS: { value: BackgroundFit; label: string }[] = [
  { value: "cover", label: "settings.bgFitCover" },
  { value: "contain", label: "settings.bgFitContain" },
];
const ANCHORS = [
  ["topLeft", 0, 0],
  ["top", 50, 0],
  ["topRight", 100, 0],
  ["left", 0, 50],
  ["center", 50, 50],
  ["right", 100, 50],
  ["bottomLeft", 0, 100],
  ["bottom", 50, 100],
  ["bottomRight", 100, 100],
] as const;

interface DragStart {
  pointerId: number;
  x: number;
  y: number;
  positionX: number;
  positionY: number;
  width: number;
  height: number;
}

/** 表示中の倍率を基準に拡大・縮小する。`cover` では等倍より小さくしない。 */
function zoomBy(slot: BackgroundSlot, delta: number): void {
  const settings = getAppearanceSettings().slots[slot];
  const scale = effectiveBackgroundScale(settings) + delta;
  setBackgroundScale(slot, effectiveBackgroundScale({ fit: settings.fit, scale }));
}

/** 表示中のビュー領域の縦横比。ビューがない・寸法を測れないときは 16:9 とする。 */
function readViewRatio(): number {
  const rect = document.querySelector(".workbench-layer:not([hidden])")?.getBoundingClientRect();
  if (!rect || rect.width <= 0 || rect.height <= 0) return 16 / 9;
  return Math.min(2.4, Math.max(0.75, rect.width / rect.height));
}

/**
 * 画像を設定したスロットの表示位置・拡大率・フィットを調整する。
 * プレビューは実際の背景と同じスタイルで描画し、ドラッグ・ホイール・キーボードで直接操作できる。
 */
export function BackgroundPreviewControl({ slot, label }: { slot: BackgroundSlot; label: string }) {
  const { t } = useTranslation();
  const settings = useAppearanceSettings().slots[slot];
  const url = useSlotBackgroundUrl(slot);
  const stageRef = useRef<HTMLDivElement>(null);
  const drag = useRef<DragStart | null>(null);
  const [dragging, setDragging] = useState(false);
  const [viewRatio] = useState(readViewRatio);
  const scale = effectiveBackgroundScale(settings);
  const scalePercent = Math.round(scale * 100);
  const isDefault =
    settings.positionX === DEFAULT_BACKGROUND_POSITION &&
    settings.positionY === DEFAULT_BACKGROUND_POSITION &&
    settings.scale === DEFAULT_BACKGROUND_SCALE &&
    settings.fit === DEFAULT_BACKGROUND_FIT;

  // React の onWheel は passive のため preventDefault できない。ネイティブのリスナーで登録する。
  useEffect(() => {
    const stage = stageRef.current;
    if (!stage) return;
    const onWheel = (event: WheelEvent) => {
      if (event.deltaY === 0) return;
      event.preventDefault();
      zoomBy(slot, event.deltaY < 0 ? ZOOM_STEP : -ZOOM_STEP);
    };
    stage.addEventListener("wheel", onWheel, { passive: false });
    return () => stage.removeEventListener("wheel", onWheel);
  }, [slot]);

  const startDrag = (event: PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0 || (drag.current !== null && drag.current.pointerId !== event.pointerId)) return;
    const rect = event.currentTarget.getBoundingClientRect();
    drag.current = {
      pointerId: event.pointerId,
      x: event.clientX,
      y: event.clientY,
      positionX: settings.positionX,
      positionY: settings.positionY,
      width: rect.width || 240,
      height: rect.height || 135,
    };
    try {
      event.currentTarget.setPointerCapture(event.pointerId);
    } catch {
      // ポインターキャプチャ非対応の環境でもドラッグ自体は続ける。
    }
    setDragging(true);
  };

  const moveDrag = (event: PointerEvent<HTMLDivElement>) => {
    const start = drag.current;
    if (!start || start.pointerId !== event.pointerId) return;
    // 拡大中または画面を覆う表示では画像を掴んで動かす向き、枠内に収まる縮小・等倍 contain では画像自体を動かす向きにする。
    const direction = settings.fit === "cover" || scale > 1 ? -1 : 1;
    setBackgroundPosition(
      slot,
      start.positionX + (direction * (event.clientX - start.x) * 100) / start.width,
      start.positionY + (direction * (event.clientY - start.y) * 100) / start.height,
    );
  };

  const endDrag = (event: PointerEvent<HTMLDivElement>) => {
    if (!drag.current || drag.current.pointerId !== event.pointerId) return;
    drag.current = null;
    setDragging(false);
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    if (event.ctrlKey || event.metaKey || event.altKey || event.nativeEvent.isComposing || event.keyCode === 229) {
      return;
    }
    const step = event.shiftKey ? 1 : 5;
    const { positionX, positionY } = settings;
    switch (event.key) {
      case "ArrowLeft":
        setBackgroundPosition(slot, positionX - step, positionY);
        break;
      case "ArrowRight":
        setBackgroundPosition(slot, positionX + step, positionY);
        break;
      case "ArrowUp":
        setBackgroundPosition(slot, positionX, positionY - step);
        break;
      case "ArrowDown":
        setBackgroundPosition(slot, positionX, positionY + step);
        break;
      case "+":
      case "=":
        zoomBy(slot, ZOOM_STEP);
        break;
      case "-":
        zoomBy(slot, -ZOOM_STEP);
        break;
      case "0":
        resetBackgroundTransform(slot);
        break;
      default:
        return;
    }
    event.preventDefault();
  };

  return (
    <div className="settings-bg-transform">
      <div
        ref={stageRef}
        className={`settings-bg-stage${dragging ? " is-dragging" : ""}`}
        style={{ "--bg-stage-ratio": viewRatio } as CSSProperties}
        role="group"
        tabIndex={0}
        aria-label={`${label}: ${t("settings.bgPreview")}`}
        aria-describedby={`settings-bg-hint-${slot}`}
        onPointerDown={startDrag}
        onPointerMove={moveDrag}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
        onLostPointerCapture={endDrag}
        onKeyDown={onKeyDown}
      >
        {url && <div className="view-bg-image" style={buildBackgroundImageStyle(url, settings)} />}
        <span className="settings-bg-hud mono" aria-live={dragging ? "off" : "polite"} aria-atomic="true">
          {`${scalePercent}% · ${settings.positionX}%, ${settings.positionY}%`}
        </span>
      </div>
      <p id={`settings-bg-hint-${slot}`} className="muted settings-bg-hint">
        {t("settings.bgPreviewHint")}
      </p>
      <div className="settings-bg-fit" role="group" aria-label={`${label}: ${t("settings.bgFit")}`}>
        {FITS.map((fit) => (
          <button
            key={fit.value}
            type="button"
            className="button"
            aria-pressed={settings.fit === fit.value}
            onClick={() => setBackgroundFit(slot, fit.value)}
          >
            {t(fit.label)}
          </button>
        ))}
      </div>
      <div className="settings-bg-controls">
        <div className="settings-bg-sliders">
          <label className="settings-range">
            <span>
              {t("settings.bgScale")} <span className="mono">{scalePercent}%</span>
            </span>
            <input
              type="range"
              min={effectiveBackgroundScale({ fit: settings.fit, scale: MIN_BACKGROUND_SCALE }) * 100}
              max={MAX_BACKGROUND_SCALE * 100}
              step={5}
              aria-label={`${label}: ${t("settings.bgScale")}`}
              value={scalePercent}
              onChange={(e) => setBackgroundScale(slot, Number(e.target.value) / 100)}
            />
          </label>
          <label className="settings-range">
            <span>
              {t("settings.bgPositionX")} <span className="mono">{settings.positionX}%</span>
            </span>
            <input
              type="range"
              min={0}
              max={100}
              step={1}
              aria-label={`${label}: ${t("settings.bgPositionX")}`}
              value={settings.positionX}
              onChange={(e) => setBackgroundPosition(slot, Number(e.target.value), settings.positionY)}
            />
          </label>
          <label className="settings-range">
            <span>
              {t("settings.bgPositionY")} <span className="mono">{settings.positionY}%</span>
            </span>
            <input
              type="range"
              min={0}
              max={100}
              step={1}
              aria-label={`${label}: ${t("settings.bgPositionY")}`}
              value={settings.positionY}
              onChange={(e) => setBackgroundPosition(slot, settings.positionX, Number(e.target.value))}
            />
          </label>
        </div>
        <div className="settings-bg-anchors" role="group" aria-label={`${label}: ${t("settings.bgAnchor")}`}>
          {ANCHORS.map(([name, x, y]) => (
            <button
              key={name}
              type="button"
              aria-label={t(`settings.bgAnchors.${name}`)}
              title={t(`settings.bgAnchors.${name}`)}
              aria-pressed={settings.positionX === x && settings.positionY === y}
              onClick={() => setBackgroundPosition(slot, x, y)}
            />
          ))}
        </div>
      </div>
      <div className="settings-row">
        <button
          type="button"
          className="button"
          aria-label={`${label}: ${t("settings.bgTransformReset")}`}
          disabled={isDefault}
          onClick={() => resetBackgroundTransform(slot)}
        >
          {t("settings.bgTransformReset")}
        </button>
      </div>
    </div>
  );
}
