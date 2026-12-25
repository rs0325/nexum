# iOS で PC グループの会話を読む

## 個人端末にインストールする

macOS、Xcode 16 以降、iOS 17 以降の実機を用意します。実機の OS に対応する Xcode を使ってください。アプリは Apple 標準フレームワークと同梱の Swift パッケージだけを使います。外部パッケージの取得、Node.js、Rust は不要です。

1. Xcode の Settings → Accounts で Apple Account にサインインし、`apps/ios/NexumViewer.xcodeproj` を開きます。
2. アプリターゲットの Signing & Capabilities で Automatically manage signing を有効にし、Personal Team または Apple Developer Team を選びます。Bundle Identifier は自分のチームで使える一意の値にします。個人の署名設定はコミットしません。
3. 実機を Mac に接続して信頼を許可し、必要に応じて端末の「設定 → プライバシーとセキュリティ → デベロッパモード」を有効にします。実行先に実機を選び、Product → Run で転送します。
4. 無料の Personal Team はプロビジョニングプロファイルの有効期間が **7 日間**です。期限切れ後は同じ Team と Bundle Identifier で再ビルドし、再インストールしてください。[Apple のアカウント案内](https://developer.apple.com/help/account/basics/about-your-developer-account)

## 接続経路を選ぶ

PC 側で「設定 → PC グループ」を開き、オーナーの PC（Hub）でグループを作成するか既存のグループを使います。招待の発行前に経路を設定します。

- **同一 Wi-Fi** では端末と Hub を信頼できる LAN に接続し、端末のローカルネットワークへのアクセスを許可します。LAN の HTTP / WS は平文で、会話や参加情報を盗み見られるリスクがあります。共有 Wi-Fi では避けてください。アプリは ATS の [NSAllowsLocalNetworking](https://developer.apple.com/documentation/bundleresources/information-property-list/nsapptransportsecurity/nsallowslocalnetworking) を有効にしています。接続できない場合は OS の制限、端末間通信の遮断、Hub の待受ポートとファイアウォールを確認します。
- **外出先** では両端末で同じ tailnet に参加し、[Tailscale Serve](https://tailscale.com/docs/reference/tailscale-cli/serve) を推奨します。Hub で `tailscale serve --bg http://127.0.0.1:<ポート>` のポートを PC グループの待受番号に置き換えて実行し、表示される HTTPS 設定を完了します。`tailscale serve status` で転送先を確認し、PC グループの「公開 URL」に `https://<host>.<tailnet>.ts.net` を保存します。アクセスは必要な端末に限定し、インターネットへ一般公開しません。
- HTTPS 接続が保存された後は HTTP / WS に降格しません。接続に失敗した場合は Tailscale、証明書、公開 URL を確認します。

## 招待して会話を開く

オーナーが「閲覧専用招待（Viewer / iOS 等）」を選んで発行し、表示された QR コードをアプリから読み取ります。カメラを許可できない場合は招待 URI を貼り付けます。招待は秘密にし、失効・使用済みの場合は再発行してください。

参加後に PC → ワークスペース → セッションを選びます。上部で過去の会話を読み込み、思考ログとツール要約はタップして展開します。上へスクロールすると追従を休止し、下矢印で最新の応答に戻れます。

初版は一覧と会話ログのリアルタイム閲覧専用です。送信・停止・承認・編集はできません。ファイル閲覧、画像・動画プレビュー、Attention Inbox は後続マイルストーンの対象です。

## 実機確認チェックリスト

OS と Xcode のバージョン、接続経路、結果を記録します。招待 URI や個人の接続先は記録しません。

- [ ] HTTPS 固定前に同一 LAN で HTTP による参加と WS による応答の逐次表示を確認する。
- [ ] 過去を読んでいる間の追従停止、最下部への復帰、ターン終了時の重複の有無を確認する。
- [ ] LAN 外から Tailscale 経由で HTTPS / WSS の参加と閲覧を確認し、HTTPS 到達不能時に平文へ戻らないことを確認する。
- [ ] バックグラウンド中に PC で会話を進め、復帰後に一覧と開いていた会話が欠落・重複なく更新されることを確認する。
- [ ] オーナーがテスト用 Viewer を失効させると、端末の接続情報と資格情報が自動で消え、再起動しても再参加を求められることを確認する。
