import "./appearance.css";
import { activeBackgroundSlot, buildBackgroundImageStyle, useAppearanceSettings, useViewBackgroundUrl, type BackgroundView } from "./appearanceStore";

/** ビューの最背面に置く背景画像。操作を受けず、画像未設定なら何も描画しない。 */
export function ViewBackgroundLayer({ view }: { view: BackgroundView }) {
  const settings = useAppearanceSettings();
  const url = useViewBackgroundUrl(view);
  const slot = activeBackgroundSlot(settings, view);
  if (!url || !slot) return null;
  return (
    <div className="view-bg-layer" data-view={view} aria-hidden="true">
      <div className="view-bg-image" style={buildBackgroundImageStyle(url, settings.slots[slot])} />
    </div>
  );
}
