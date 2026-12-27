# Changelog

Nexum は **SimVer（通常版 `MAJOR.MINOR`、緊急パッチ版 `MAJOR.MINOR.PATCH`）** でバージョンを管理しています。

- 単一正本: [VERSION](VERSION)（例: `1.0` または `1.10.1`、先頭 `v` なし）
- 3 桁必須マニフェスト（`Cargo.toml` / ルート `package.json` / `apps/web/package.json` / `packages/rpc-types/package.json` / `crates/nexum-desktop/tauri.conf.json`）: 通常版は `MAJOR.MINOR.0`（例: `1.0.0`）、パッチ版は `MAJOR.MINOR.PATCH`（例: `1.10.1`）
- 検証コマンド: `node scripts/check-simver.mjs`

---

## `1.17` — 2026-12-27

- **ファイルのドラッグ＆ドロップ添付修正とセッションパネル全体ドロップ対応**（#439 / PR #443）:
  - Tauri WebView イベントからのドロップ受信へ修正し、機密領域の拒否を維持しつつ管理・外部 Worktree ファイルの添付と `HostPath` 添付の MIME・サイズ・画像サムネイル補完に対応。セッションパネル全体へのドロップとオーバーレイ表示を追加。
- **ファイル右クリックメニュー拡張（実行・ファイル実体コピー・ファイル名コピー）**（#440 / PR #444）:
  - フォルダ・ファイルタブ共通の右クリックメニューへ、ネイティブ確認ダイアログ付きの OS 別実行可能ファイル起動、3OS 対応の OS クリップボードファイル実体コピー、およびファイル名コピーを追加し、内部機密ファイル保護と実行対象再検証を整備。
- **送信済み・エージェント出力の画像表示改善と 3OS ネイティブファイルアイコン対応**（#441 / PR #445）:
  - 画像・動画の縦横比維持と表示サイズ・クリック領域を改善し、送信済み添付・エージェント出力・コンポーザ間の閲覧操作を統一。Windows / macOS / Linux の OS ネイティブファイルアイコン取得・安全なパス検証・キャッシュを実装。
- **プロンプト・出力カードの右クリックメニュー追加とタイムラインツールバー集約**（#442 / PR #446）:
  - プロンプト・出力カード単位の右クリックメニュー（生テキスト表示切替・Markdown／テキストコピー・折りたたみ／展開）と送信済みプロンプトの Markdown 整形表示を追加し、タイムラインツールバーを右クリックメニューへ集約。

---

## `1.16` — 2026-12-26

- **ローカルファイル閲覧・外部起動のワークスペース境界制限撤廃**（#431 / PR #432）:
  - `nexumd` の `fs.read_file` / `fs.list_dir` / `fs.preview_image` と `nexum-desktop` 外部起動コマンドのワークスペース・`<data_dir>` 境界制限を撤廃し、入力正規化と `canonicalize` 後の危険パス（UNC / DeviceNS / ADS / 予約デバイス名）遮断へ統一。Web ファイルビューアの `~/` パス・外部フォルダ遷移・Markdown 内ローカル画像プレビュー連携に対応。
- **テスト実行時の Peer Group LAN リスナーのループバック限定**（#433 / PR #434）:
  - `DaemonOptions.allow_peer_lan_non_loopback`（既定 `false`、本番バイナリ起動時のみ `true`）を導入し、テスト既定時は LAN リスナーを `127.0.0.1` / `[::1]` バインドへ限定してローカル到達可能 URL 自動検出（UDP プローブ等）をスキップ。
- **iOS アプリの別 LAN・モバイル回線 + VPN 経由接続と経路変更時再接続の修正**（#435 / PR #436）:
  - `Info.plist` の ATS 設定とアプリ層 `PeerTransportPolicy` のプライベート/VPN 宛先検証を整合させ、`PeerClient` の HTTPS/HTTP 並列ヘルスチェック・勝者 URL 昇格・`ping` タイムアウト・`NWPathMonitor` によるネットワーク経路変更時の即時接続確認・再接続を実装。

---

## `1.15` — 2026-12-26

- **iOS ネイティブアプリ追加・Web パリティ UI 刷新**（PR #394–#398、#404–#408、#412–#414、#416、#418、#421、#422、#424、#426）:
  - `NexumViewer` / `NexumViewerCore` に閲覧専用 Viewer とデュアルロール Member を追加。セッション作成、プロンプト送信・途中介入、添付、Attention Inbox、会話検索、ファイル閲覧、画像・動画プレビュー、Worktree/Diff に対応。
  - ダーク・ライトテーマ、チャット中心シェル、左スワイプドロワー、タイトルタップのボトムシート、統合コンポーザー、`UIScrollView` による画像ズーム、キーボード終了ジェスチャーを追加。WebSocket 初期 `ping` による受信停止を修正。
- **外部ワークスペースのファイルアクセス修正とセキュリティ境界強化**（PR #393）: 外部リンクされた Git Worktree、Scratch セッション、別登録ワークスペースでのファイル閲覧拒否と外部アプリ起動失敗を修正。

---

## `1.14` — 2026-12-25

- **会話内画像・動画のチャット風縮小サムネイル表示 & タップ拡大・再生ライトボックス（#385 / PR #386）**:
  - 会話タイムライン内のユーザー添付およびアシスタント応答の画像・動画を角丸の縮小サムネイル（複数添付は横並び折り返し）で表示し、動画は先頭フレーム＋再生オーバーレイ表示へ刷新。
  - タップ／キーボード操作で拡大表示・動画再生できる Portal ライトボックスを追加し、Triage Inbox 選択肢内での誤承認・ワンキー誤発火防止および `FileViewerModal` との `Escape` 分離に対応。
- **PC グループのリモート接続における接続先 PC のモデル・プロバイダ状態同期（#383 / PR #384）**:
  - `PeerGroupStatusResult`・`PeerWireFrame::Snapshot`・`DaemonEvent::PeerSnapshotSynced` へ秘匿済みプロバイダ接続一覧（`provider_connections`）を追加し、非ブロッキング背景プローブおよび 3 台以上 Hub リレー（`MembersSync` 先行順序保証・DoS 上限付き）でリアルタイム同期。
  - `AgentSessionPanel`・`SessionCreateModal`（内蔵ハーネス `driver_id` 単位集約含む）・`Sidebar` で接続元ではなく接続先ピアのモデル一覧・既定モデル／推論レベル・コンテキスト上限・認証状態を反映（旧版ピア互換フォールバック維持）。

---

## `1.13.2` — 2026-12-23

- **多重起動（Split-Brain）防止・起動時 Keychain 非ブロック化・Peer グループ再接続整合性の修正（#380 / PR #381）**:
  - `data_dir` 単位の排他ファイルロック（`daemon.lock`）および専用終了コード（`EXIT_CODE_LOCK_CONFLICT = 73`・`EXIT_CODE_PORT_IN_USE = 74`）を導入し、同一 `data_dir` に対する複数 `nexumd` 同時起動と `--port 0` フォールバック多重起動を防止。
  - 起動時の Web Push（VAPID 鍵）および Peer グループ鍵の OS キーリング読込をオンデマンド／非同期バックグラウンド化し、macOS 署名変更に伴うキーチェーン許可待ちでも `/health`・`daemon.json` 応答がブロックされないよう改善。
  - `peer_group.reconnect` 実行時に SQLite の最新グループ設定・メンバー候補 URL とインメモリ状態を再同期し、旧接続先への滞留やオフライン誤表示を解消。

---

## `1.13.1` — 2026-12-23

- **別 LAN・Tailnet・汎用 VPN 越えでの PC グループ接続強化（#377 / PR #378）**:
  - マルチエンドポイント自動検出、IPv4/IPv6 デュアルスタック待受、LAN ポート永続化、事前本人性検証付き巡回フォールバック、Member 接続先 URL 編集、45 秒受信ウォッチドッグ、macOS 非同期検出に対応。
- **遠隔表示およびデーモン起動時のポート競合検知・他アプリ誤表示防止（#373 / PR #375）**:
  - 遠隔表示における Tailscale Serve のポート競合検知・空きポート推奨・Origin 判定を追加し、デーモン起動時のポート競合検知により他アプリの誤表示を防止。
- **添付ファイルのみでのプロンプト送信・キュー・途中ステアリング対応（#372 / PR #376）**:
  - プロンプト本文が空でも添付ファイルのみで送信・待機キュー登録・途中ステアリングができるよう修正。
- **セッション切替時の会話タイムラインスクロール位置保持（#371 / PR #374）**:
  - セッションを切り替えて戻った際に会話タイムラインのスクロール位置を保持するよう修正。

---

## `1.13` — 2026-12-23

- **長大セッション描画・セッション切替・状態配信・イベント読込パフォーマンス最適化（PR #361・#362・#364・#369）**:
  - 超長大・大量行のアシスタント本文を含むセッション表示時のメインスレッド完全フリーズを解消（`RichMessageView` の `marked.lexer` 前段での 1 パス走査ウィンドウ切り出し・コードフェンス補完・段階／チャンク全文展開、略語注釈の上限復元・軽量描画、タイムライン段階マウントの文字数・行数バジェット制御とユーザー発話保護）（#369）。
  - セッション切替を `startTransition` と段階描画（末尾 4 件→24 件）へ移行し、`RichMessageView` メモ化・`useDeferredValue` 適用、`ToolCallCard` / `ThoughtCard` の 32 KB 超長文初期打切り、コードハイライト・ローカルメディア取得の可視領域遅延、Prism トークン結合を導入（#364）。
  - `session.events` 読み取り時に連続する同種デルタ（`text_delta` / `thought_delta` / `tool_call_output_delta`）を集約して時刻境界を保全し、バッチ読込・有界走査上限および降順メタデータ探索をカバリングインデックス化するマイグレーション `0013` を追加（#362）。
  - `DaemonConnection` の状態購読と詳細購読の分離、Sidebar の `lease-wait` 最小セレクタ化・1 秒タイマー局所化、タイムライン更新の早期終了・再計算省略、`SubagentsTasksSection` の `useDeferredValue` 化により不要再描画を削減（#361）。
- **プロンプト入力・添付メディア表示・途中ステアリング・Inbox 改善（PR #353・#354・#355・#356・#357・#365）**:
  - プロンプト入力欄（ライブ Markdown モード）で複数行・ブロック横断の文字選択・編集・Undo に対応し、箇条書き／番号付きリスト（`*`・`-`・`1.` 等）のガター・余白・枠外からのドラッグ選択やスクロール追従を修正（#353・#365）。
  - 会話ログでユーザー添付およびエージェント出力（ACP・Claude・Codex）の画像・ローカル動画（MP4 / WebM / QuickTime / Ogg）プレビュー表示に対応し、Inbox・FileViewer へ接続（プレビュー上限 10 MiB・CSP `media-src 'self' blob:`・Windows verbatim パス正規化とアクセス境界維持）（#357）。
  - 未送信の添付ファイルと画像プレビューを `attachmentDraftStore` でセッション単位に保持し、セッション切替後の消失・混線と ObjectURL リークを解消（#354）。
  - `acp:agy` の安全ステップ境界における途中入力ステアリング反映と同一 `turn_id` チェーン実行、および実行中 FIFO ステアリングドレイン・競合再試行を実装（#356）。
  - Inbox 自動起票の 1 行化を廃止して最大 1,200 文字で Markdown 構造と改行を保持し、`RichMessageView` の単一改行描画（`breaks: true`）と詳細見出し・質問ラベルの改行表示を修正（#355）。
- **macOS 配布バンドルのコード署名封緘・自己監査と CI 安定化（PR #368）**:
  - `crates/nexum-desktop/tauri.conf.json` に `bundle.macOS.signingIdentity = "-"` を設定し、リリースワークフローで任意 CLI の事前統合・署名後の `.app` 変更排除・Apple 署名シークレット連携（未設定時の空環境変数回避）・`.app` / `.app.tar.gz` / `.dmg` のコード署名自己監査を追加。あわせて macOS ワークフローのランナーとタイムアウトを見直し、ドキュメントへ初回起動・署名手順を追記。

---

## `1.12` — 2026-12-22

- **Inbox 質問選択 UI・Markdown 描画・誤検知防止（#335・#339・#345 / PR #342・#340・#346）**:
  - ACP・Claude・Codex の質問ツール形式と複数選択回答プロトコルを正規化し、Markdown 説明付き選択カードおよび複数質問・複数選択の一括回答フォームを実装（通常応答の明示的な選択要求に隣接する連続リストからの選択肢抽出・`reply_as_turn` 次ターン返信・Canvas からの Inbox 誘導を含む）。
  - Triage Inbox の説明文・応答プレビュー・選択肢説明を安全な Markdown 描画へ統一。
  - 自動 Inbox 起票で修正報告・引用内ラベル・非隣接リストの誤検知を防止。
- **セッション個別ランタイム再起動・待機キュー/途中ステアリング安定化（#336・#337 / PR #343・#344）**:
  - セッション右クリックメニューから個別ランタイム（MCP 適用等を含む）を再起動できる `session.restart` RPC・Peer Group ルーティング・サイドバー操作を追加。
  - 待機キューの自動送出を CoreStore 側へ一元化し、Claude CLI の途中ステアリング送信境界での早閉じ競合を修正。
- **右ペインの `dynamic_agents` MCP ワーカー稼働表示（#338 / PR #341）**:
  - 右ペインのサブエージェント・タスク欄に `dynamic_agents` MCP ワーカーの稼働状態を表示するよう対応。

---

## `1.11` — 2026-12-21

- **セッション実行信頼性・エラー解消・外部 CLI 強化（#321〜#325・#332 / PR #326〜#331・#333）**:
  - ターン終了の SQLite 原子永続化、累積 ACK の追い越し遮断、自動再接続時のリプレイ復旧を実装し、旧ターンの遅延 `TurnFinished` 分離および再アタッチ失敗時の孤児回収・未終了ターンの `TurnFinished(Error)` 補完を追加。
  - `send_turn` をドライバー受理先行へ変更し、実行中競合時にセッション状態を破壊せず `Conflict` を返却するよう改善。
  - 外部 CLI 3 プロトコル（Claude CLI / Codex App Server / ACP）への `reasoning_effort` 伝達に対応。ACP では明示モデルの厳格検証（effort サフィックス付きモデル ID の正規化応答許容・フォールバック禁止）と通知順序保証を導入し、Claude バックグラウンド処理のタイムアウトを分離。
  - Web タイムラインでの先行ターン誤終了を解消し、未完了ツール・回答待ち表示と待機キュー保護、右ペイン非同期サブエージェントの稼働表示維持を修正。
- **モバイル遠隔表示・Web UI 埋込配信と逆プロキシ認証修正（#320 / PR #330）**:
  - ビルド済み Web UI を Gzip 圧縮して `nexumd` バイナリへ組み込み、厳格 CSP・不在アセット 404・パストラバーサル防御・未組込時の 503 診断画面・認証 POST の CSRF 検証・Tailscale 非 443 ポート検出・HTTP 403 再接続ループ防止を実装。
- **途中ステアリング（モード A / T3Code 準拠）対応（#300〜#305 / PR #306〜#311）**:
  - ターン実行中に追加指示を即時反映できる途中ステアリングを実装（`session.steer` 共有契約・ワーカー IPC・オーケストレータの Idle 自動昇格／Peer Group 透過ルーティング・Claude Code / Codex App Server / 内蔵ハーネス各ドライバー・Web UI の即時送信と複数発話タイムライン描画）。
- **長大セッション読込・描画パフォーマンス最適化（#312〜#315 / PR #316〜#319）**:
  - `session.events` の JSON 三重変換排除と末尾ターン境界ページング、CoreStore の末尾先行ロードおよび過去ターン段階取得、`Collapsible` の初回遅延マウント、`SubagentsTasksSection` の走査高速化と `TurnView` 単位メモ化を実施。
- **UI/UX 改善・Inbox 依頼自動起票・Claude 終了ハング対策（#286〜#292 / PR #293〜#299）**:
  - 完了済みツール・思考カードおよび右ペイン過去履歴の既定折りたたみ、外観設定でのプロンプト・応答文字サイズ調整、ファイル名・パス種別カラー表示、背景画像余白修正を実装。
  - アシスタント応答からの実行依頼・実機確認・質問を Inbox へ自動起票する機能と、`claude-cli` バックグラウンドパイプ継承による終了ハング修正を追加。

---

## `1.10.1` — 2026-12-20

- **ワーカー IPC のフレーム破損・出力途切れと異常切断時のゾンビワーカー残留を修正（#276 / #283）**:
  - `nexum-worker` の `session_host` / `pty_host` における `tokio::select!` 配下の非キャンセル安全なフレーム読込を専用リーダータスク + `mpsc` チャネルへ分離し、フレーム送信をヘッダー＋ペイロードの単一バッファ書込へ統一して、イベントバースト時のフレーム破損・出力途切れ・頻繁なエラー切断を解消。
  - 異常切断・アイドル再接続・終了タイムアウト時のゾンビワーカー残留を防ぐ回収処理と、起動時刻・引数照合による PID 再利用防御を追加。
- **異常終了・停止時の `TurnFinished` 保証、起動中ロック分離・即時キャンセル、および ACP `ask_question` の Inbox 返信連携（#279 / #284）**:
  - ワーカー異常終了・停止・送信失敗時に未完了ターンの `TurnFinished` を確実に補完し、ステータスや作業中表示の永久残留を防止。
  - `session.create` 時のランタイム事前ステージング、起動中 `session_lock` の解放とキャンセル可能なワーカー起動・即時中断を導入。
  - `acp:agy` などの `ask_question` ツール呼び出しを `reply_as_turn` 形式の要対応として Inbox へ登録し、回答時に `send_turn` で自動返信・直接チャット送信時に自動クローズするよう連携。
- **チャット送信の即時反映、未完了作業中タイマー防御、および実行中ツールログ折りたたみ不具合の修正（#277 / #282）**:
  - 送信直後のコンポーザ即時クリアと楽観的ターン表示、起動中の停止・キャンセル・キュー操作に対応。
  - セッション稼働状態と最新ターンに基づく作業中判定ガードを導入し、完了済み・異常終了後の「作業中」残留を解消。
  - 実行中ツールがある `WorkProgressGroup` を自動展開・作業中維持するよう修正し、作業中に折りたたまれてログが見えなくなる不具合を解消（あわせて待機質問トーン・Inbox 重複抑止および初期バンドルサイズ最適化を実施）。
- **右ペイン「サブエージェント・タスク」へのセッション内タスク進捗・ツール由来サブエージェント表示（#278 / #281）**:
  - `update_steps` / `TodoWrite` / `TaskCreate` / `TaskUpdate` / `update_plan` 等のタスク進捗、および `invoke_subagent` / `swarm(add)` / `Agent` / `Task` 等のツール由来サブエージェントを右ペインへ表示するよう拡張。
- **SimVer 3 桁パッチ版（`MAJOR.MINOR.PATCH`）対応と `1.10.1` 更新（#275 / #280）**:
  - `VERSION` 正本・SimVer 検証スクリプト・リリースワークフローで 3 桁パッチ版を受理するよう拡張し、各マニフェストおよび `THIRD_PARTY_NOTICES.html` を `1.10.1` へ更新。

---

## `1.10` — 2026-12-19

- **Inbox 確認質問・承認の生 JSON 表示解消、回答待ち中の「作業中」表示修正、および 5 分自動タイムアウト撤廃（#272）**:
  - Inbox 詳細ペインでの `payload_json` 生出力を廃止し、確認質問（`AskUserQuestion` / `requestUserInput`）・秘密入力・確認タスクでは内部用 JSON を非表示（選択肢に説明がある場合は構造化して表示）とし、ツール承認・リース競合・予算／ステージゲートのみ内部 ID を除いた構造化詳細として整理表示するように改善（破損・不明 JSON もフェイルクローズで非表示）。
  - 未処理のブロッキング要対応（ローカルおよび PC グループ接続先セッション双方）がある間は、サイドバー・セッションヘッダ・タイムライン作業経過・ワークフローキャンバスで「作業中 / 実行中」のカウントアップとパルスを停止して「回答待ち / 要対応」表示へ切り替え、回答直後に同一ターン内でも即座に作業中へ復帰するよう修正。
  - Claude Code / Codex / ACP ドライバーの権限要求・ユーザー質問における既定待機タイムアウト（5 分 / 15 分）を無制限（`None`）へ変更し、回答待ち中に自動で閉じないように修正（ターンキャンセル・セッション停止・CLI 終了 EOF 時の確実な待機解放を強化）。

---

## `1.9` — 2026-12-19

- **AGY (ACP) 起動引数・認証判定・モデル適用とワーカーエラー伝播の修正（#269）**:
  - `acp:agy` プリセットの起動引数を `["--acp"]` から実サブコマンドの `["acp"]` へ修正し、AGY セッション送信時に起動即終了して「内部エラー」となる不具合を解消。
  - `acp:agy` の認証状態判定で `agy login --status` を優先判定するよう改め、共有ディレクトリ配下の既存ファイルのみによる誤陽性 `Authenticated` を防止。
  - `AcpDriver` で ACP の `AUTH_REQUIRED`（`-32000`）を `ErrorCode::Unauthorized` へ写像、実行ファイル解決（`find_executable`）と未存在時の `DriverError::Unavailable` 写像、およびエージェントが `config_options` に `model` を公開する場合の `session/set_config_option` 適用（新規・再開双方）を実装。
  - デタッチワーカー（`nexum-worker` ⇄ `nexumd`）間で `DriverError::error_code()` を構造化エラーコードとして保持・復元するようにし、`unauthorized` / `secret_not_configured` / `driver_unavailable` 等が一律「内部エラー」に丸め込まれないよう修正。また、ローカルセッションの `unauthorized` 時にも UI から「プロバイダー設定を開く」導線を表示するよう改善。

---

## `1.8` — 2026-12-19

- **Claude Code 双方向ツール承認・質問 → Inbox 連携（#252）**: `--permission-prompt-tool stdio` による `control_request` / `control_response` に対応し、ツール実行承認や `AskUserQuestion` を Nexum Inbox から双方向に承認・拒否・回答可能に（危険コマンド検査・キャンセル連動・タイムアウト安全中断対応）。
- **Codex 公式 `codex app-server` ネイティブ Rust ドライバー化 & 双方向 Inbox 連携（#253）**: Codex 接続を公式 NDJSON JSON-RPC 2.0（`codex app-server`）のネイティブ実装へ刷新し、コマンド実行・ファイル変更・権限昇格承認および `item/tool/requestUserInput` 質問を Inbox へ双方向統合（トークン増分計測・`PermissionMode` 連動・セッション承認対応）。
- **Inbox 拡張（返信可能な完了セッション一覧 & `AgentTask` / `inbox_task`）（#254）**: バックグラウンドでターン完了したセッションを Inbox の「返信可能」一覧および未読バッジへ集約し 1 クリックでセッションを開ける導線を追加。さらにエージェントがユーザー確認タスクを起票できる `AttentionKind::AgentTask`・`attention.create_task` RPC・内蔵ハーネスツール `inbox_task` を実装（非ブロッキングタスクの永続保持対応）。
- **AGY（Antigravity）公式利用枠 `%` のグループ・ウィンドウ別表示（#255・#266）**: `agy usage --json` の `groups[].buckets[]`（`command.data.groups` ラッパー形式含む）からグループ別・時間枠別（5h / Weekly）の公式残枠 `%` とリセット時刻をパースし、使用量モーダル・右インスペクタへ表示。
- **使用量モーダルの即時表示・SWR キャッシュ・スケルトン UI & 初回 CSS 修正（#256・#264）**: バックエンドのローカル走査／OAuth／AGY 利用枠 SWR キャッシュとデーモン起動時バックグラウンドウォームアップ、フロントエンド LRU キャッシュおよびスケルトンローダーを実装し、モーダル開放時の空表示待ちを解消。初回起動直後の遅延ロードでもオーバーレイ CSS が確実に適用されるよう修正。
- **セッション切替時のラグ解消（#257）**: タイムラインの一括 `O(N)` イベント投影・ウィンドウ末尾描画・Markdown 字句解析 LRU キャッシュ・用語注釈の遅延／重複抑止・右ペイン不要リマウント削減により、履歴の長いセッション間の切替を高速化。

---

## `1.7` — 2026-12-18

- **既存セッションでの他プロバイダー横断モデル切替（#233）**: 作成済みセッションから他プロバイダー・他ドライバーのモデルを選択・切替可能に（会話コンテキスト引継ぎ・稼働中ガード・`nexum-harness` プロバイダー接頭辞維持対応）。
- **定額プラン公式 OAuth 利用枠 `%` 可視化 & 「上限を編集」撤廃（#234・#244）**: 意味のない手動上限編集フォームとダミー上限を撤廃し、Claude Code・Codex 等の公式 OAuth テレメトリおよびローカルログから 5 時間枠・7 日間枠の消費率 `%`・残量 `%`・リセット時刻をリアルタイム表示（オフライン／429 時は観測トークン数へ安全フォールバック）。
- **現在使用中モデル・推論レベル（Effort）の常時具体表示 & ローカルカタログ自動検出（#236・#243・#248）**: Claude Code / Codex 等のローカル設定・最新モデルカタログから実既定モデル名と Effort を自動検出し、ヘッダー・コンポーザ・サイドバーに具体的なモデル名と Effort を常時表示。AGY 等の推論レベル接尾辞付きモデルバリアントもベースモデル 1 件へ集約・整形。
- **会話メッセージ個別折りたたみ & 一括開閉（#235）**: 自分の入力・エージェント応答を個別に 1 行プレビューへ折りたたみ可能にし、ヘッダーから全ターンを一括折りたたみ／展開できるように改善。
- **カスタム背景画像の位置・拡大率・フィット調整（#237）**: 外観設定に 16:9 ドラッグ／ホイール操作プレビュー、3×3 アンカー、X/Y 位置・拡大率（50–300%）・`cover` / `contain` 切替を追加。
- **逆三角形ロゴへのアイコン統一 & 起動スプラッシュ（#247）**: デスクトップ／トレイ／Web ファビコン・PWA マニフェストを逆三角形ロゴに統一し、起動待機中は診断カードを一瞬表示せず中央の大きな逆三角形ロゴがゆるやかに濃淡点滅するスプラッシュ画面を実装（障害・タイムアウト時は診断画面へ自動フォールバック）。

---

## `1.6` — 2026-12-18

### PC グループ接続（複数 PC の統合操作）
- 自分の複数のデスクトップ PC を 1 つの PC グループにまとめる機能を追加（グループ作成 PC をハブとする双方向 WebSocket トンネル、60 秒・単回使用の招待コード / 招待 URI / QR コード、メンバー失効、LAN 専用リスナーと公開 URL の併用）
- 別 PC のワークスペース・セッション・要対応をリアルタイム同期し、指示送信・中断・停止・承認・ファイル閲覧・差分確認・ワークツリー操作を透過 RPC ルーター経由でそのまま実行可能に（厳格アローリスト・ピアスコープ ID 検証・SSRF 防御・管理系 RPC のループバック限定）
- 参加後のピアトークンを OS キーリングにのみ保存し、SQLite マイグレーション `0011`（`peer_local_identity` / `peer_groups` / `peer_group_members`）を追加
- 左サイドバーに専用の「接続済み PC」グループ（PC ごとのオンライン状態・セッション一覧・この PC で新規セッション）を追加し、設定モーダルへ「PC グループ」タブ（作成・参加・招待・LAN / 公開 URL 設定・再接続・離脱・失効）を追加
- 別 PC のセッションを表示中の Dock へ開けるようにし（自端末のワークスペースが無い場合も表示可能）、右インスペクタではワークツリー・差分を扱いつつローカル専用のターミナル操作を出さないよう整理。Triage Inbox とセッション作成モーダル（実行先 PC 指定）も PC グループに対応

### プロバイダー接続設定・CLI / 認証ライブ検出・利用可能モデル限定ピッカー
- 設定モーダルに「プロバイダー」タブを追加し、導入済み CLI のバージョン・ログイン状態・API キー / クラウド IAM の設定状況を一覧表示（有効化切替・API キーの登録 / 削除・実行ファイルパス・ホームディレクトリ・エンドポイント上書き・再検査・接続テスト）
- 外部 CLI と内蔵ハーネスのプロバイダーを読み取り専用・無課金のプローブで並列検出し、トークン・API キー・メールアドレス等を応答やログへ含めない設計で実装（SQLite マイグレーション `0012` の `provider_connections`）
- モデルピッカーを利用可能なプロバイダーのモデルだけに限定し、候補が無い場合は「設定 → プロバイダー」へ直接移動できる導線を追加。セッション作成モーダルからもプロバイダー設定を開けるよう配線
- セッション引き継ぎ（外部ツールからのインポートおよび Nexum 内フォーク）時に、前回のモデルと推論レベル（Effort）設定を自動引き継ぎするよう対応
- モデル・プロバイダーのアイコンを MIT ライセンスの標準アイコン集（`@lobehub/icons-static-svg`）へ統一

### ドキュメント刷新
- `README.md` / `README.en.md` を一般ユーザー向けの製品紹介・導入ガイドへ刷新
- 設計・開発情報を `docs/architecture.md`（v1.6 設計・認証二層分離の内部設計・`nexumd` オプション・PC グループ / プロバイダー接続）、`docs/forking-guide.md`（自動アップデート配布先の差し替え）、`CONTRIBUTING.md`（ソースビルド手順）へ集約

---

## `1.5` — 未リリース

### 40px 単一行タイトルバー・タブレス最大 4 分割 Workspace Dock・T3 風左サイドバー / 右インスペクタ
- 40px 単一行カスタム統合タイトルバーを実装（非最大化時の折返し・縦伸び解消、左上 WS ドロップダウン撤去、空白領域の標準右クリックメニュー抑止）
- Workspace Dock の上部タブバーを廃止し、最大 4 ペインのフラット座標投影型リサイズ分割表示へ刷新（分割・閉鎖時に既存ペインをアンマウントせず状態を維持）
- 左サイドバーを T3 風の階層レイアウトへ刷新し、最上部セッション検索・ワークスペース横断の論理プロジェクト管理（作成・編集・削除・ドラッグ並べ替え・折り畳み）・アクティブ / 完了タブ分離・カスタム右クリックメニューを追加
- 右インスペクタペインを新設し、Worktree / Terminal の折り畳み管理、サブエージェント / タスク一覧、GitHub サマリー（PR / Issue / チェック状態）、およびトークン使用量・コスト・利用枠サマリーを統合表示

### インアプリファイルビューア・統合ブラウザー・デスクトップ Drag&Drop 連携
- インアプリファイルビューア（パンくず・外部エディタ分割ドロップダウン `Ctrl+O`・行番号 / プレビュー切替・右ファイルツリー）および統合ブラウザーを追加
- URL / ファイルパスのカスタム右クリックメニューと、5 層防御を備えた `fs.read_file` / `fs.list_dir` RPC を実装
- デスクトップネイティブ `DragDrop` 連携を実装し、OS エクスプローラーからのファイル / フォルダ添付およびワークスペース境界外ファイルの一時許可証ステージングに対応

### GitHub 風リッチプレビュー・プロンプト入力刷新・作業経過 / コンテキスト可視化
- エージェント出力に GitHub 風リッチプレビュー（GFM Markdown / Mermaid 図の遅延ロード描画 / CSV テーブル / サンドボックス化 HTML+CSS プレビュー）を追加
- 作業経過の既定折りたたみ表示（`〇分〇秒作業しました ▸`）、コンテキスト使用率 `%`＋SVG ミニゲージ、全 5 箇所（サイドバー・ヘッダ・プロンプト・Canvas 等）のモデル＋推論レベル表示、および純 MIT モデル / 歯車アイコン刷新を実装
- プロンプト入力欄に Markdown ライブ自動整形 ⇔ Raw 切替入力、ファイル添付ステージング、`@` ファイル検索・`$` スキル補完・`/` コマンド補完、モデル / 推論レベル選択、および入力設定の永続化を実装

### 独立モーダル群・左縦タブ 10 カテゴリ統合設定モーダル
- 独立モーダル群（SVG グラフ版「使用量・上限」、GitHub、「ハーネス設定」、縦タブ「リモートツール」）を整備
- 左縦タブ 10 カテゴリの統合設定モーダル（一般［言語 / テーマ］・外観［カスタム背景画像 / Canvas ドット背景］・プロンプト・全 22 操作キーボード録音キーバインド（RC3 で 23 操作へ拡張）・通知音［Web Audio］・辞書・遠隔アクセス・会話の引き継ぎ・閉じ方・アプリ情報）を実装

### 略語・専門用語アシスト拡充（700 語・4 スコープ階層）& Workflow Canvas 強化
- 内蔵辞書を 700 語（日英）へ拡充し、`Markdown` 等の小文字一致・`ON/OFF` 誤判定を修正、ドラッグ選択範囲からの辞書登録およびポップオーバーのビューポート自動追従に対応
- 辞書スコープを 4 階層（`global` / `project` / `workspace` / `session`）へ拡張し、上位スコープからのインポート UI を追加
- Workflow Canvas に 4 スコープ表示・ノード「開く」操作・エッジ太線化・モデル / 稼働時間表示を追加

### Desktop 体験強化・多層防御セキュリティ
- デスクトップアプリにカスタム統合タイトルバー IPC、ウィンドウ閉鎖時の終了選択ダイアログ（`ask` / `tray` / `quit_app` / `quit_all` 永続化）、および `--data-dir` / `NEXUM_DATA_DIR` による隔離起動（WebView プロファイル分離・単一インスタンス隔離）を実装
- ローカル画像プレビュー API（`fs.preview_image`）および `fs.read_file` / `fs.list_dir` のシンボリックリンク検証・ワークスペース境界制限・MIME / サイズ検証や、許可オリジン限定 WebView IPC など多層防御セキュリティを強化

### RC3: 表示品質・操作性の最終改善
- 共通エラーサニタイザ `formatUserError` を全画面のエラー表示へ適用し、RPC エラーコード・内部パス・serde / SQLite 診断などの内部値を画面へ出さず翻訳済み文言のみを表示。端末失効は `ConnectionSnapshot.deviceRevoked` で判定し、接続エラー欄にも識別子を露出しない
- プロンプト入力欄をリアルタイム WYSIWYG Markdown ライブエディタへ刷新（リスト自動継続・IME 変換保護）し、音声入力はデスクトップ版 Windows で OS ネイティブ音声認識へ連携して接続失敗を解消
- 送信キーをキーバインド設定の `composer.submit`（全 23 操作）へ統合し、`Enter` / `Mod+Enter` / `Shift+Enter` / `Alt+Enter` 等を自由に録音・未割当にできるよう変更（旧「Ctrl/Cmd+Enter で送信」設定は自動引継ぎ）。送信コンボ以外の `Enter` 系は改行として扱い、送信ボタンのツールチップと入力欄のヒントへ現在のキーを表示
- 左サイドバーを検索・一覧・下部固定フッターの 3 層へ再構成し、SSH / SFTP / DB Inspector を単一の「リモートツール」ボタンへ集約。選択中セッションの強調表示と、分割ペインで表示中のセッション表示を Dock のペイン配置とリアルタイム同期
- 空ペインの未選択案内カードを撤去し、分割表示の操作を他セッションの右クリックメニューへ一本化
- 使用量ダッシュボードをコスト・トークン・キャッシュ節約額・API 推定単価・純 SVG ドーナツ上限表示へ刷新し、`usage.summary` に SQLite 多軸集計を追加
- 統合ブラウザーをデスクトップ版で Tauri ネイティブ子 WebView 表示へ切り替え、`iframe` 埋め込みを拒否するサイトも表示可能に変更
- ファイルビューアと統合ブラウザーを「開いているビュー」として複数保持し、最小化（右ペインへ自動復帰導線を表示・トップバー右ペインボタンに最小化件数バッジ）、ビュー内左サイドバーでのファイル ⇔ ブラウザー横断切替、右ペインからの 1 クリック復帰に対応。再認証画面への遷移時は全ビューを閉じてネイティブ子 WebView を残さない
- テーマを黒〜灰のモノクロームパレットへ刷新し、ファイルビューアに純 MIT の Prism による遅延シンタックスハイライトを追加（初期バンドル予算 `< 150 KB gzip` を維持）

### 権限モード統一・Scratch セッション・カード不透明度・使用量上限・右ペイン整理・操作性仕上げ
- 5 種類の標準セッション権限モード（`approval_required` / `auto_edit` / `auto` / `full_access` / `plan`）を UI・RPC・Claude CLI・ACP ドライバー・内蔵ハーネス横断で統一実装（SQLite マイグレーション `0010`）
- 隔離されたスクラッチワークスペースへ自動保存する「ワークスペースなし（Scratch）」セッション作成に対応（サイドバー・空状態画面・ワークスペース 0 件時の `session.new` キーバインドから即時開始可能）
- 外観設定へプロンプトカード・エージェント出力カードの不透明度スライダー（`0%`〜`100%`、文字の視認性を維持した背景アルファ制御）を追加し、`document.documentElement` の CSS 変数へ常時同期
- 使用量モーダルの「上限」タブを消費率 `%` ドーナツゲージへ刷新し、Codex ロールアウトのレート制限など公式 CLI のローカルテレメトリを優先表示（未取得時はプロバイダ別 5 時間 / 週間参考上限の編集可能フォールバックを表示し、コンテキスト枠は混在させない）
- 右インスペクタペインを「共通（開いているビュー）」と「このセッション（Worktree・セッション単位のターミナル・サブエージェント / タスク）」の 2 ゾーンへ明確に分離
- Diff ビューアの `+/-` マーカー・左端アクセントバー・ファイル変更バッジを高コントラスト化
- サイドバー・右ペイン・チャットの思考 / ツール / 作業経過カード・Inbox 一覧ペインに滑らかな開閉アニメーションを導入
- ハーネス設定モーダル（Harness Studio）の縦ナビゲーションを整理し、グループ見出しと選択中タブの強調を明確化
- Workflow Canvas に連結コンポーネント一括ドラッグ（既定 `Ctrl`+ドラッグ、キーバインド `canvas.dragConnected` で全 24 操作として設定変更可能）を追加
- Triage Inbox の左一覧ペインを折り畳み可能にし、未処理件数バッジ付きの復帰ボタンを追加

---

## `1.4` — 未リリース

### 大容量 SQLite ゼロコピー WAL MVCC 読取・T3 Code V2 実スキーマ対応・12 ツール探索保証
- 最大 16 GiB の大容量 SQLite に対するゼロコピー読み取り専用 WAL MVCC 読取・高速指紋算出を実装し、64 MiB 以下および Torn-SHM 時は安全な `TempDir` 複製フォールバックで非破壊に読み取り可能に改善
- T3 Code V2 実スキーマへ完全対応（`orchestration_v2_projection_messages.payload_json` / `search_text` からの本文抽出、内部サブエージェント子スレッドおよび空ドラフトスレッドの除外、`orchestration_v2_projection_threads.payload_json` からのメタデータ抽出、`orchestration_v2_projection_provider_threads` の `nativeThreadRef.nativeId` による真のネイティブ再開 ID 解決）
- 12 ツール横断探索にツール別最低保証枠（`DEFAULT_DISCOVER_LIMIT = 240`、`GUARANTEED_PER_SOURCE_QUOTA = 15`）を導入し、`SessionImportModal` でツールチップ選択時のオンデマンド `source_kinds` 再探索および重複排除マージに対応
- `import.discover` に `.git` 直接走査による Git トポロジー高速ローカル解決と固有作業ディレクトリの並列事前解決を導入し、候補探索の応答速度を大幅に高速化

### 起動時・定期自動アップデート確認 & トップバー更新導線
- デスクトップアプリに起動 5 秒後・4 時間定期・フォアグラウンド復帰時のサイレント自動アップデート確認を実装（通信失敗時は無音で破棄し、既存の更新検出状態を保護）
- 更新検出時のトップバー「vX.Y に更新」/「Update to vX.Y」ボタンおよびモバイルナビの更新通知導線を追加し、`UpdateModal` への初期キャッシュ引き継ぎとモーダル内「再確認」ボタンを整備

---

## `1.3` — 未リリース

### ゼロ摩擦ダイレクトセッション引継ぎ
- 12 ツール（T3 Code / Antigravity / Claude Code / Codex / Gemini CLI / OpenCode / Cursor / GitHub Copilot Chat / Cline / Roo Code / Continue / Aider）のローカル会話を自動検出
- 各ツールが使用中の SQLite データベースを、元ファイルへロックも書き込みも行わない読み取り専用スナップショット経由で読み取り
- 会話の作業フォルダから Git ルート / worktree を解決し、登録済みワークスペースへの自動割当、未登録なら自動作成
- 引継ぎモーダルを刷新し、ツール別チップ（件数付き）・キーワード検索・割当先ワークスペースのバッジ・「このまま引き継ぐ」1 クリック・複数選択の一括引継ぎ（進捗表示・失敗時も残りを継続）に対応。旧フォーク UI とネイティブ再開トグルを撤去
- 引継ぎ完了後は割当先ワークスペースへ切り替えて会話を開き、そのまま続きを送信可能。実行ドライバーが無い場合のみ閲覧専用で取り込み、再引継ぎの案内を表示
- ワークスペース 0 件でもトップバー・ウェルカム画面・サイドバー・モバイルナビから引継ぎを開始可能

### OS ネイティブのフォルダ / ファイル参照
- パス入力欄に「参照…」ボタンを追加し、デスクトップ版は OS ネイティブのダイアログ、ブラウザ・リモート PWA ではデーモン経由の Web フォルダブラウザで選択可能
- ワークスペース追加・会話の探索パス（フォルダ / 会話ログファイル）・割当先フォルダ・SSH 秘密鍵・DB インスペクタ・Harness Studio のファイル指定に適用

---

## `1.2` — 未リリース

### デタッチワーカーによる無停止アップデート
- エージェントセッションとローカル端末（PTY）をデーモン本体から切り離したワーカー `nexum-worker` で実行し、アップデート時の `nexumd` 切替中も稼働中の作業を中断せず継続
- アップデートモーダルに稼働中のエージェント・ターミナル件数と継続実行の案内を表示し、デーモン切替中の進捗表示を実態に合わせて変更
- デーモン再接続時、終了していない端末の PTY WebSocket を自動で張り直し、スクロールバックの再送で画面が二重表示されないよう初期化してから復元

### 略語・専門用語アシスト
- エージェント出力中の略語を、内蔵辞書（日英）・ワークスペース / グローバルのカスタム辞書・会話内の定義表現から 0 トークンで解決してハイライトし、ホバー・タップで解説ポップオーバーを表示
- 辞書に無い意味は、明示的なボタン操作時だけ任意設定の専用エージェントへ前後の最小抜粋を送って調査し、結果をワークスペース辞書へキャッシュ（選択したドライバー・認証層のみを使用し、従量課金 API への自動フォールバックなし）
- 表示設定・専用エージェント設定・カスタム辞書（検索・編集・JSON 入出力）・内蔵辞書プレビューを備えた辞書管理モーダルを追加
- 内蔵辞書・ポップオーバー・辞書管理モーダルを遅延チャンクへ分離し、`check-bundle-size.mjs` の混入検査対象へ登録して初期ロードバンドル上限を維持

---

## `1.1` — 2026-12-13

### ワンクリック署名付き自動アップデート
- `branding/brand.toml`（フォーク境界 #1）へ `updater_endpoint` / `updater_pubkey` を追加し、未設定フォーク環境では安全に無効化される設計を確立
- `nexum-desktop` に Ed25519（Minisign）署名検証付き自動アップデートを統合し、インストール直前の稼働中 `nexumd` グレースフル停止および起動時の旧版 `nexumd` 自動入替を実装
- Web UI にトップバー更新バッジと遅延ロード `UpdateModal`・About モーダルからの手動更新確認導線を追加
- `scripts/resolve-tauri-brand-config.mjs`（`--updater` / `--updater=auto` / `--no-updater`）、`scripts/package-release.mjs`（4 ターゲット `.sig` 収集・Minisign 署名自己監査・`latest.json` 決定論的生成・`SHA256SUMS.txt` 収録）、および `.github/workflows/release.yml` の署名付き配布パイプラインを整備

### エージェント別リソースモニター（タスクマネージャー）
- セッション・エージェント単位の CPU / メモリ使用量と子孫プロセスツリーを収集・表示するリソースモニター（タスクマネージャー）を追加
- コマンドライン引数内のトークン・API キー等の秘密情報を自動マスクし、誤操作を防ぎつつ対象プロセスツリーを安全停止可能に改善

---

## `1.0` — M6: 3OS 横断検証・ライセンス通知・フォーク検証・正式公開

### バージョン / リリース基盤
- `VERSION` を `1.0`、全マニフェストを `1.0.0` へ確定し、`scripts/check-simver.mjs` の `--expect-tag` 検査を強化
- `.github/workflows/ci.yml` および `.github/workflows/release.yml` による 3OS（Windows / macOS / Linux）検証・配布パイプラインを整備
- `scripts/package-release.mjs` による配布パッケージング基盤を追加

### ライセンス通知 / 配布同梱
- 純 Node.js による `scripts/generate-third-party-notices.mjs`（`--check` モード付き）で `THIRD_PARTY_NOTICES.html` を自動生成
- `nexumd` の `GET /notices` / `GET /third-party-notices.html` 配信および Web UI トップバーの About / サードパーティライセンスモーダルを追加
- `deny.toml` における Tauri v2 未改変推移依存 `MPL-2.0` 5 クレート例外を `THIRD_PARTY_NOTICES.html` へ明記

### フォーク境界検証 / ドキュメント完備
- `scripts/test-fork-smoke.mjs` およびコア層のブランド非結合ガードを整備
- `README.md`、`README.en.md`、`CHANGELOG.md`、`CONTRIBUTING.md`、`docs/forking-guide.md`、`docs/architecture.md` の 6 点を `v1.0` 正式版へ同期

---

## `0.6` — M5: スマホ遠隔 PWA・Passkey・VAPID Web Push・セッション移植

### DB マイグレーション
- SQLite マイグレーション `0005_remote_pwa_and_imports.sql` を追加

### クレート / バックエンド
- `crates/nexum-importer` を新設（Codex / Gemini CLI / OpenCode / Claude Code / T3 Code の 5 ソース読み取り専用アダプター）
- 60 秒単回 QR ペアリング、純 Rust WebAuthn Passkey RP 検証、`__Host-` HttpOnly Cookie セッション、端末失効時の即時 WS `4401` 切断を `crates/nexumd/src/remote_auth.rs` / `pwa.rs` へ実装
- 自己完結 ECDSA P-256 VAPID Web Push（RFC 8291/8292、`410 Gone` 自動削除）および補助 Webhook（Discord / Slack / ntfy）配信基盤を `crates/nexumd/src/web_push.rs` へ実装
- SSRF 検証・M5 RPC（`rpc_m5.rs`）・PWA 配信（`/manifest.webmanifest`, `/sw.js`）を追加

### UI / テスト基盤
- モバイル最適化 PWA（Service Worker）、Cookie 認証モード、遅延ロード遠隔認証・設定・セッション移植 UI、日英 i18n を追加
- 決定論的フィクスチャ検証、`webauthn_pairing_test`、`web_push_webhook_test`、`m5_e2e_remote_push_import` を整備

---

## `0.5` — M4: SSH/SFTP・クラウド接続・排他 Lease・PostgreSQL 共有・DB Inspector

### DB マイグレーション
- SQLite マイグレーション `0004_leases_and_remotes.sql` を追加
- PostgreSQL 共有台帳マイグレーション `migrations_pg/0001_shared_leases_and_remotes.sql` を追加

### クレート / バックエンド
- `crates/nexum-lease` を新設（`host + os_user + scope` 排他制御、`lease_epoch` フェンシング、待機キュー、切断猶予、強制回収、秘密マスク監査ログ）
- `crates/nexum-remote` を新設（`russh` / `russh-sftp`、ポートフォワード、`ProxyJump` / `ProxyCommand`、GCP IAP、AWS SSM、Colab Enterprise プリセット）
- `crates/nexum-db-inspector` を新設（`sqlparser` Fail-Closed 静的分類、SHA-256 承認ゲート、内蔵 DB MCP ツール `nexum_db_schema` / `nexum_db_query`）
- `crates/nexum-storage/src/postgres.rs` による PostgreSQL 共有台帳モード、`nexumd` の M4 RPC（`rpc_m4.rs`）・`nexum-harness`・`nexum-extensions` 統合を実装

### UI / テスト基盤
- 遅延ロード Lease Monitor / SFTP Explorer / DB Inspector および Workflow Canvas の `LeaseWait` 表示を追加
- `lease_engine_test`、`remote_ssh_sftp_test`、`db_inspector_test`、`postgres_shared_test`、`m4_e2e_lease_remote_db` を整備

---

## `0.4` — M3: 内蔵カスタム可能ハーネス（7 軸カスタマイズ）& ワークフロー DAG

### DB マイグレーション
- SQLite マイグレーション `0003_harness_and_workflows.sql` を追加

### クレート / バックエンド
- `crates/nexum-harness` を新設（`genai` SSE 正規化、`rmcp` MCP クライアント、7 ネイティブツール、プロンプト合成、コンテキスト圧縮・退避、承認ポリシー & 予算サーキットブレーカー、6 箇所の `stdio JSON` ライフサイクルフック、ステージ DAG 実行）
- `nexum-core` に `SecretStore`（OS キーリング連携）・プリセットローダを追加、`presets/harnesses/`・`presets/providers/` を整備
- `nexumd` へ `NexumHarnessDriver`、14 RPC、`WorkflowCoordinator` を統合

### UI / テスト基盤
- `React.lazy` による 7 軸 GUI ハーネスエディタ、Prompt Inspector、プロバイダキー管理 UI を追加
- `control_plane_test`、`llm_tools_mcp_test`、`harness_workflow_storage_test`、`m3_harness_workflow_e2e` を整備

---

## `0.3` — M2: Attention Inbox・3 ビュー即時切替・フォーク UI 拡張点

### DB マイグレーション
- SQLite マイグレーション `0002_attention_and_canvas.sql` を追加

### クレート / バックエンド
- `crates/nexum-contracts` / `LiveSession` 契約を拡張
- `AcpDriver` 承認ブリッジ、`MockDriver` 待機制御、`diff_worktree` を実装
- `nexumd` へ `AttentionInbox` 永続化・優先度ソート・新規 6 RPC を統合

### UI / テスト基盤
- Workspace Dock / Workflow Canvas（`@xyflow/react`）/ Triage Inbox の 3 ビュー即時切替 UI、DiffViewer を追加
- **フォーク境界 #4** `apps/web/src/extensions/`（`registerDockPanelExtension` / `registerCanvasNodeExtension`）を整備
- `attention_canvas_test`、`m2_attention_canvas_e2e` を整備

---

## `0.2` — M1: コア永続化・外部エージェント統合・PTY & Worktree・Dock UI

### DB マイグレーション
- SQLite マイグレーション `0001_init.sql` を追加（WAL + FTS5 + `seq_id` イベント永続化）

### クレート / バックエンド
- `crates/nexum-storage` に SQLite WAL・FTS5・`seq_id` 永続化層を実装
- `crates/nexum-drivers` に `AcpDriver`、`ClaudeCliDriver`、`MockDriver`、`portable-pty` 端末管理、Git worktree ラッパーを実装
- `nexumd` へ M1 全機能を統合し、WS `seq_id` 欠損ゼロ復帰を実現

### UI / テスト基盤
- Web 正規化 `seq_id` ストア、遅延ロード Workspace Dock（`dockview-react`）、`@xterm/xterm` PTY UI、日英 `i18next` を実装
- `sqlite_storage_test`、`agent_drivers_test`、`pty_worktree_test`、`m1_e2e_resilience` を整備

---

## `0.1` — M0: リポジトリ骨格・最小 `nexumd` + Tauri v2・起動性能実測

### 基盤構築
- 純 MIT リポジトリ骨格（`LICENSE`, `deny.toml`, `VERSION`, `branding/`）および `AGENTS.md` 規約を確立
- `crates/nexum-contracts` → `packages/rpc-types` 自動生成パイプライン、`scripts/check-simver.mjs`、`scripts/resolve-tauri-brand-config.mjs` を整備
- 最小 `nexumd` + `nexum-desktop`（Tauri v2、2 段階トレイ常駐・コールド起動並列化）+ React 初期シェルを構築

### ベンチマーク
- `scripts/bench-startup.mjs` および `apps/web/scripts/check-bundle-size.mjs` による実測（[docs/benchmarks/m0-startup.md](docs/benchmarks/m0-startup.md)）:
  - `nexumd` アイドル RSS 中央値 `10.89 MB`（基準 `< 30 MB`）
  - デスクトップ コールド起動中央値 `788 ms`（基準 `< 800 ms`）
  - トレイ Warm 再表示中央値 `7 ms`（基準 `< 200 ms`）
  - Web 初期バンドル gzip 合計 `90.86 KB`（上限 `150 KB`）
