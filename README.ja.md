# Hermes Sessions

Hermes Agentの会話を接続先・プロファイルごとに整理し、タイトルや作業ディレクトリで検索する非公式のターミナルアプリです。macOS向け開発プレビューです。

## 実データなしで試す

rustup、Xcode Command Line Tools、Python 3を用意し、リポジトリ直下で実行します。初回ビルドには通信が必要です。

```sh
cargo build --locked --release
target/release/hermes-sessions --snapshot 100x24
cargo test --locked --release
```

スナップショットは空の画面を表示します。テストには架空のセッションとMarkdownを使います。

## 自分の環境で使う

互換性のあるHermes CLIとherdrを用意し、まず検証用プロファイルで `python3 scripts/launch.py` を実行します。Pythonは `hermes --print-runtime-command` から取得します。必要なら `HERMES_SESSIONS_PYTHON` で指定してください。実行時にもbridgeが必要なので、ビルド後にソースを移動しないでください。

**閲覧専用ではありません。** 送信時にツール実行や課金が発生し、ピン留め・名前変更・アーカイブは保存状態を変更し得ます。先にバックアップを取り、接続先とプロファイルを確認してください。互換性を確認できない操作は拒否される場合があります。実環境のSSHや全バージョンの互換性は未検証です。キャッシュや下書き、実際の会話をIssueに添付しないでください。

MIT。依存ライブラリは各ライセンスに従います。詳しくは[英語版](README.md)を参照してください。
