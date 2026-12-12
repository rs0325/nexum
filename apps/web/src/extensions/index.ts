// フォーク境界 #4: 追加 UI パネル・カスタム Canvas ノードの登録点。
// フォーク側の登録はこのファイルで `registerDockPanelExtension` / `registerCanvasNodeExtension` を呼び出す。
// Dock と Canvas の遅延チャンクから読み込まれるため、初期バンドルには含まれない。
export * from "./registry";
