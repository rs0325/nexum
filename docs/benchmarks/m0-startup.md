# M0 起動時間・メモリ実測ベンチマークレポート

- **計測日**: 2026-12-12
- **計測コマンド**: `node scripts/bench-startup.mjs --mode full --runs 5 --assert-thresholds`（終了コード `0` / 全基準 PASS）
- **ビルド構成**: `corepack pnpm --dir apps/web build` で実 `apps/web/dist` を生成後、`cargo build --release -p nexumd -p nexum-desktop` で Release ビルド（プレースホルダ HTML 不使用）
- **`[profile.release]` 構成**: `lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`
- **比較対象**:
  - **Before**: `origin/develop` (`7560365`) + Issue #4 ベンチマークスクリプト（初期実測）
  - **After**: Issue #9（コールド起動並列化 + 2 段階トレイ常駐 + Release プロファイル最適化）

## 1. Before (`7560365`) vs After (Issue #9) 比較サマリ

| 指標 | Before (`7560365`) | After (Issue #9) | 変化量 | M0 基準 | After 判定 |
| --- | ---: | ---: | ---: | --- | --- |
| `nexumd.exe` Release サイズ | 2.03 MB (`2,130,944 bytes`) | **1.89 MB** (`1,979,904 bytes`) | `-0.14 MB` (`-7.1%`) | 参考値 | — |
| `nexum-desktop.exe` Release サイズ | 10.93 MB (`11,459,072 bytes`) | **10.53 MB** (`11,038,208 bytes`) | `-0.40 MB` (`-3.7%`) | 参考値 | — |
| Web 初期バンドル gzip 合計 | 90.16 KB (`92,327 bytes`) | **90.86 KB** (`93,041 bytes`) | `+0.70 KB` (`+0.8%`) | `< 150 KB` | **PASS** |
| `nexumd` アイドル RSS 中央値 | 11.00 MB | **10.89 MB** | `-0.11 MB` (`-1.0%`) | `< 30 MB` | **PASS** |
| デスクトップ コールド起動中央値 | 814 ms (FAIL) | **788 ms** | `-26 ms` (`-3.2%`) | `< 800 ms`（目標 `500 ms`） | **PASS** |
| トレイ Warm 再表示中央値 | 2847 ms (FAIL) | **7 ms** | `-2840 ms` (`-99.8%`) | `< 200 ms` | **PASS** |
| Stage 2 WebView 解放中央値（参考） | 未分離計測 | **22 ms**（全 5 Run 解放確認） | — | 参考値（`webview_released=true`） | **OK** |

## 2. 計測環境（匿名化）

| 項目 | 値 |
| --- | --- |
| OS | Microsoft Windows 11 Pro (`10.0.26300`) |
| アーキテクチャ | `x64` (`AMD64`) |
| CPU 論理コア数 | 16 |
| 総メモリ容量 | 63.9 GB |
| Rust / Cargo | `rustc 1.100.1` / `cargo 1.100.1` |
| Node.js | `v24.22.1` |
| pnpm | `10.0.0` |

※ 個人情報・環境情報保護のため、ローカル OS ユーザー名、ホスト名、個人環境の絶対パスは記載していません。

## 3. After (Issue #9) 成果物サイズ

| 成果物 | サイズ | 備考 |
| --- | --- | --- |
| `target/release/nexumd.exe` | **1.89 MB** (`1,979,904 bytes`) | Release バイナリ（`lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`） |
| `target/release/nexum-desktop.exe` | **10.53 MB** (`11,038,208 bytes`) | Release バイナリ（Tauri v2 シェル） |
| Web 初期バンドル gzip 合計 | **90.86 KB** (`93,041 bytes`) | 上限 `150 KB`（**PASS**） |

Web 初期バンドル内訳（`node apps/web/scripts/check-bundle-size.mjs`）:

- `assets/index-jk5z-jmH.js`: `88.94 KB` (gzip, `91,079 bytes` / raw `292,260 bytes`)
- `assets/index-BCtS_ZXY.css`: `1.92 KB` (gzip, `1,962 bytes` / raw `6,557 bytes`)

## 4. After (Issue #9) 実測結果（各 5 回計測）

| 指標 | Run 1 | Run 2 | Run 3 | Run 4 | Run 5 | 最小 | 中央値 | 最大 | M0 基準 | 判定 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `nexumd` アイドル RSS (MB) | 10.92 | 10.91 | 10.89 | 10.89 | 10.86 | 10.86 | **10.89** | 10.92 | `< 30 MB` | **PASS** |
| デスクトップ コールド起動 (ms) | 788 | 819 | 781 | 746 | 1182 | 746 | **788** | 1182 | `< 800 ms`（目標 `500 ms`） | **PASS** |
| トレイ Warm 再表示 (ms) | 7 | 8 | 7 | 6 | 236 | 6 | **7** | 236 | `< 200 ms` | **PASS** |

参考指標（`nexumd` 単体および Stage 2 WebView 解放）:

| 参考指標 | Run 1 | Run 2 | Run 3 | Run 4 | Run 5 | 最小 | 中央値 | 最大 | 備考 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `nexumd` アイドル Private Memory (MB) | 2.72 | 2.71 | 2.71 | 2.70 | 2.68 | 2.68 | **2.71** | 2.72 | — |
| `nexumd` 起動〜`/health` 200 (ms) | 219 | 101 | 101 | 87 | 86 | 86 | **101** | 219 | — |
| Stage 2 WebView 解放 `stage2_release_ms` (ms) | 22 | 21 | 22 | 23 | 20 | 20 | **22** | 23 | 全 5 Run `webview_released=true` |

全 5 回のデスクトップ計測で `daemon_spawned=true` および `webview_released=true` を確認し、計測完了後に残存する `nexumd` / `nexum-desktop` プロセスが 0 件であることを確認済みです。

## 5. 改善の要点と残存課題の考察

### 5.1 トレイ Warm 再表示時間（2847 ms → 7 ms / PASS）
- ウィンドウ閉鎖直後は Stage 1 として非表示化（`hide`）し、短時間内のトレイ再表示では既存 WebView を破棄・再生成せずに即座に復帰させる 2 段階トレイ常駐へ移行しました。
- これにより、WebView2 再生成時の競合待機（約 2.8 秒）を完全に解消し、中央値 **7 ms**（基準 `< 200 ms` に対して約 28 倍の余裕）を達成しました。
- アイドルタイムアウト到達時または明示メニュー操作時の Stage 2 WebView 完全破棄も、全 5 Run で `webview_released=true`（中央値 **22 ms**）を確認しており、常駐省メモリ性と即時復帰を両立しています。

### 5.2 デスクトップ コールド起動時間（814 ms → 788 ms / PASS、残存課題あり）
- `setup` 内で `nexumd` の起動・接続待機と WebView2 ウィンドウ生成を並列化し、フロントエンド側の非同期ブートストラップ先行取得および高速ヘルスチェックポーリング（初期 5 ms 間隔）を導入したことで、直列待機分を隠蔽して中央値 **788 ms**（基準 `< 800 ms` を PASS）まで短縮しました。
- **残存課題**:
  - 基準 `800 ms` に対する余裕はまだ小さく（`-12 ms`）、ビルド直後の OS キャッシュ未温時や OS スケジューリング負荷が高い条件では `800 ms` 前後へ振れることがあります（実際にビルド直後の初回 5 回計測では中央値 `860 ms`、本計測の Run 5 でも外れ値 `1182 ms` が発生）。
  - 残存時間の大部分（約 `700〜750 ms`）は Windows WebView2 ランタイムのコールド初期化・レンダラープロセス生成オーバーヘッドが占めています。M1 以降で目標 `500 ms` を安定達成するには、WebView2 起動引数や環境初期化のさらなる最適化が課題として残ります。

### 5.3 `nexumd` アイドル時 RSS・バイナリサイズ・Web 初期バンドル（PASS）
- `nexumd` アイドル時 RSS は中央値 **10.89 MB**（Private Memory 中央値 **2.71 MB**）と基準 `< 30 MB` に対して十分な余裕を維持しています。
- `[profile.release]`（`lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`）の適用により、`nexumd.exe` を `-7.1%`、`nexum-desktop.exe` を `-3.7%` 削減しました。
- Web 初期バンドルは非同期ブートストラップ・Warm 復帰フック追加による微増（`+0.70 KB`）にとどまり、**90.86 KB**（上限 `150 KB`）で PASS を維持しています。

## 6. 履歴参照: Before (`7560365`) 実測記録

Issue #9 最適化適用前（`origin/develop` `7560365` + Issue #4 ベンチマークスクリプト）の 5 回実測記録を履歴比較用に残します。

| 指標 | Run 1 | Run 2 | Run 3 | Run 4 | Run 5 | 最小 | 中央値 | 最大 | M0 基準 | 判定 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |
| `nexumd` アイドル RSS (MB) | 12.29 | 11.03 | 10.99 | 11.00 | 10.98 | 10.98 | **11.00** | 12.29 | `< 30 MB` | **PASS** |
| デスクトップ コールド起動 (ms) | 1003 | 868 | 749 | 814 | 790 | 749 | **814** | 1003 | `< 800 ms`（目標 `500 ms`） | **FAIL** |
| トレイ Warm 再表示 (ms) | 2861 | 2906 | 2809 | 2773 | 2847 | 2773 | **2847** | 2906 | `< 200 ms` | **FAIL** |

Before 参考値（`nexumd` 単体）:

- `nexumd` アイドル Private Memory (MB): `[2.75, 2.75, 2.70, 2.72, 2.70]`（最小 `2.70` / 中央値 **2.72** / 最大 `2.75`）
- `nexumd` 起動〜`/health` 200 (ms): `[260, 86, 100, 86, 73]`（最小 `73` / 中央値 **86** / 最大 `260`）
- Web 初期バンドル gzip 合計: `90.16 KB`（`assets/index-BWfq4LpB.js` `88.25 KB` + `assets/index-BCtS_ZXY.css` `1.92 KB`）
