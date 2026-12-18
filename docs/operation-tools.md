# 業務ツール aw-job

サーバーと同じ Cargo プロジェクトでビルドする。コンテナ版にも同梱する。単独で実行でき、スケジューラーの設定は変更しない。

```sh
cargo build --locked --release
target/release/aw-job list
(
  set -eu
  umask 077
  work=$(mktemp -d)
  printf '{"directory":"%s"}\n' "$work" >"$work/config.json"
  target/release/aw-job freshness "$work/config.json"
  rm "$work/config.json"
  rmdir "$work"
)
```

空のディレクトリでは MONITOR_STALE を出す。コマンドの書式は `aw-job TOOL CONFIG [ARG ...]`。CONFIG は実行者所有で他者に権限のない通常ファイルにする。JSON のパスには絶対パスか `~/` で始まるパスを使う。個人名、業務データ、アカウントや対象の一覧は公開リポジトリに置かない。出力には非公開の識別子や業務内容が含まれる場合がある。

|ツール|設定の主なキー|動作と書き込み|
|---|---|---|
|freshness|directory|監視結果の鮮度を判定|
|baseline|directory, legacy|過去28日を集計し last-summary.json を置換。--dry-run で表示のみ|
|ledger|ledger, section, table|期限や保留を判定|
|weekly|research, state, output|週別に集計。output 省略時は標準出力|
|scratch|profile|作業場所の更新時刻を変更。--dry-run に対応|
|watch-report|events, cursor, state, title, stale_minutes|差分と監視停止を検知し位置を記録。--daily で位置を変更せず集計|
|routine|state, services, restic, image, docker, ssh_config, log|services、backup、colima の各モードで点検。通知済み記録やログを更新|
|refill|database, agent, host, colima, docker, socket, containers|空きメモリと実行枠を照合し候補のみ表示|
|containment, delegates|gate と directory または profile, seen, errors, prefix, notified|外部の申請ゲートから状態を読み、再通知時刻や連続失敗数を記録。承認権限は不要|
|canary, patrol|environments または directory, base_url, flow, log_group, profile, region|監視と処理結果の照合。クラウド側の参照権限が必要|
|compose|cursor, profile, region, log_group|ログの差分を集計|
|sheet|sheet, range, state|表の内容をハッシュで比較|
|newer|account, room, database, cursor|チャットの更新を確認|
|tracker|account, mode, database, rooms, exclude, accounts, state|チャットの差分を同期。ローカルのDBと担当記録を更新|
|comments|repository, author, phrase, prefix, cursor|対象コメントを抽出|
|promises, releases|organization, project と state, tag_prefix, owner_status または workflow, cursor|対応状況またはリリースの差分を確認|
|reviews|organization, projects, reviewer, team, draft_gates, signature, hold|レビュー待ちを判定。--latency 7 で直近7日分を集計|
|events|organization, projects, author, reader, labels, empty, cursor, log, database, agent|全対象の取得後にイベントと位置を記録。本文は保存しない。--dry-run に対応|
|flow|organization, projects, workflows, state, database, order, agent, team, manual, since, patterns, waits, marker|ci は失敗状態、slots は候補の優先度を記録。daily は集計のみ|

GitHub は gh、クラウド監視は aws、ホストの観測は ssh、colima、docker などを使う。これらの外部プログラムと認証は配布イメージに含まれない。外部プログラム自身の実装と依存は別途確認する。認証を必要とする場合は、対象の処理だけに秘密管理サービスから AW_V2_CHATWORK_TOKEN、AW_V2_SHEETS_TOKEN、AW_V2_FLOW_HEADERS など必要な値を渡す。認証情報を設定ファイルや引数に書かない。

## 切り替え前の確認

- 合成データで成功、取得失敗、再試行、同一入力の再実行を確認する。テスト用の時刻指定や応答データを本番設定に混ぜない。
- 旧版と出力文や記録項目が異なる場合がある。特に通知の抑制条件とバックアップの既報判定、本文を省く処理は運用側の判定を突き合わせる。
- 対象ごとに起動経路を一本化し、実行ファイル、引数、設定、外部認証の権限を確認する。コマンドごとに異なる実行枠を並列に動かせる。同じ対象の同じ時刻を二重に実行しない。
- 本番で送信や更新を伴う確認は通常の実行時刻に限る。終了コードだけで完了扱いにせず、受領先と状態の両方を確認する。

## 追加の監視と集計

|ツール|主なキー|動作|
|---|---|---|
|guard|directory, profile, region, log_group, starts, completions, queue_prefix, quiet, prewarm, instance|通常起動は計測と記録。--signal は最後の通知判定を読む。別の実行枠にする|
|log-counts|directory, profile, region, groups|直近30分のエラーを並列集計し日別の記録へ追記|
|forum|url, staff, state|新規投稿、追加コメント、7日間未返信の再通知を判定。--dry-run で記録を変更しない|
|inbox|organization, author, recipient, team, decision, hints, ledger, output|未回答の問い合わせを台帳や既読状態と照合。本文を複製せず参照リンクを保存|
|apply-watch|organization, project, assignee, title, errors, marker, public_key, key_path|申請の残り時間を確認。移行済みのリリースで公開鍵の一致を確認した場合に旧監視の終了を記録|
|sim-idle|state, log, simlog, skip|最終利用、開発ツール、人の操作を確認。--apply がある場合のみ3時間以上未使用のシミュレーターを終了。強制終了はしない|
|monthly|base_url, sheet, groups, titles|前月のCSVを集計。--apply がある場合のみ月次と日別の2タブをまとめて追加。片方だけあるときは停止。両方ある場合は全セルを元データと照合し、差異があれば上書きせず停止。値は文字列として保存|

forum と monthly の読み取りにはそれぞれ AW_V2_FORUM_TOKEN と AW_V2_USAGE_TOKEN を使う。monthly の書き込みには AW_V2_SHEETS_TOKEN も必要。既定でも外部への読み取りが発生する。既存の認証ファイルは読み込まない。既存の報告文に含まれる氏名やコメント本文を省くため、担当者は必要に応じて元サービスを参照する。

tidy は animas、devices、avds、tabs、trees、fd、log、owners を設定する。通常は停止中の端末の整理候補とディスクなどの警告だけを出す。--apply は対象の仮想端末を削除する。実行前に所有者の接頭辞、端末の保存場所、除外対象を点検する。iOS は3日、Android は7日を経過した候補を再確認する。Android のロックや使用中のプロセスが見つかった端末は削除しない。

## 定期処理の実行範囲

- inventory は home、output、roots、locks、apps、editors、tools、metadata で調査範囲を指定する。認証ファイルは属性だけを扱う。prune が true のときだけ14日を超えた日別記録を整理する。
- crawl は queries に時刻別の検索語、sources に公式サイト、keywords、exclude、relevance に判定語を設定する。正午は直接取得し、それ以外は Brave または DuckDuckGo を使う。directory に prefix で始まる Markdown を作る。検索語は公開可能なものに限る。
- device-env は引数なしで前回の報告を表示する。--scheduled は端末の状態を記録する。--scheduled --apply は条件を満たす場合に監査記録を残して専用の仮想端末を作成・起動する。実機への適用は未検証。
- usage の check は前週の集計と送信用ファイル作成までを行う。送信履歴と所属を照合する。出力と中間データは非公開領域に限定する。AW_V2_USAGE_TOKEN と AW_V2_USAGE_HEADERS を処理単位で与える。USAGE_WAIT の次回は取得済みの結果を再利用する。外部への投稿は行わない。
- release の tick はリリースの状態を照合する。tick --apply は本番の実行依頼を発行できるため、旧経路の停止と承認条件の検証が済むまで使用しない。AW_V2_RELEASE_SECRET は実行時だけ与える。応答が不明な場合は uncertain で停止し、運用者が実行番号を照合する。
- inspector は稼働中のリソースを修正版の有無で集計する。securityhub は profiles ごとに差分を比較し state を更新する。--dry-run で状態の更新を省く。見えなくなった指摘は要確認とする。
- audit-month は directory にある最新の月次監査報告から件数と要対応の上位5件を読み取る。月初実行を想定して前日が属する月を選ぶ。監査判定の再計算や外部通知は行わない。
- handoff は GitHub の PR、レビュー、CI とローカルのタスクや稼働記録を照合する。--dry-run で外部の読み取りと判定を行い、状態の保存を省く。--daily は日次集計に使う。GitHub CLI の認証が必要。
- amplitude は --dry-run で前回の観測結果と未解決分を検査する。通常実行は AMP_KEY と AMP_SECRET でエクスポートを取得し、メモリ上で処理する。開始後に中断した枠は uncertain として残る。再実行前に前回の取得と保存状況を確認する。初期状態を空で代用しない。
- backend は直近3時間のログを最大5クエリ並列で取得する。queries はクエリ名をキー、検索式とロググループ配列の組を値にする。rules はしきい値と週次条件、state は履歴のファイル。AWS CLI と usage と同じ認証用環境変数が必要。--check-rules は外部接続せずに検索設定の構造と合成データの判定を確認する。--dry-run は読み取りと判定までを行い、月曜の週次集計と保存を省く。取得や検証の失敗は ATTENTION と非ゼロ終了で示す。出力は判定と集計に絞り、個別のログや旧版の実行ディレクトリは複製しない。通知済みの確認が取れない場合は次回も判定対象にする。

## 切り替え前の確認

公開リポジトリに運用先の設定やデータは含めない。旧版の状態ファイルの形式や通知の受け手が期待する出力と異なる場合がある。移行先の状態は別に保管し、実時刻の対象範囲、未解決分、集計結果、再実行防止を照合する。スケジューラーへの登録と実環境での同等性確認は別途行う。外部 CLI の実装やインストール要件は配布環境に依存する。

## 既存の定期処理を一件ずつ切り替える

既存の cron.md の定義と実行台帳を維持しながら、個別のコマンドを aw-job に切り替えられる。外部スケジューラーが bridge を使う場合と、Rust 単独で時刻を管理する場合の両方に対応する。

1. bridge plan で定義の digest を取得する。元のコマンドと置き換え先の両方について権限を確認する。設定ファイルは運用者だけが編集できるようにする。
2. DATA/run/cron-v2/native/ の下に digest をファイル名とする JSON を置く。拡張子は .json。digest、tool、args（文字列配列）、config（設定オブジェクト）を含める。秘密の値、fixture、as_of は含めない。
3. DATA/run/cron-v2/native.allow に「定義の digest、半角空白、JSON ファイル全体の SHA-256」を1行ずつ書く。両ファイルのモードは 0600。実行時刻を避けて配備する。従来の承認も必要。サーバーと同じ場所に aw-job を置く。
4. bridge inventory の route が native になったことを確認する。定刻の実行で終了状態と成果物を確認する。bridge exec の native_dispatch は起動を試みた記録で、業務完了は runs と突き合わせる。
5. 全対象を移したら DATA/run/cron-v2/native-only を作成すると、未移行のシェル実行も拒否する。移行中は登録のない定義は従来どおり実行する。承認だけ、または設定だけが残る状態、ハッシュ不一致、権限不足の場合は停止する。登録を外す際は両方を退避する。

## Linux ホストとメールの業務

- json-history は連続する複数行 JSON を読み、配列を原子的に置換する。--dry-run は既存の配列と内容を比較する。入力は input、出力は output に指定する。
- weekly-check は直近の木曜と翌金曜について、成果物と宛先別の送信記録を照合する。directory、profile、recipient、task が必要。--date YYYYMMDD で対象日を固定できる。
- kernel-check は apt-cache と dpkg で候補版を比較し、changelog の先頭リリースに issue が含まれるかを調べる。--dry-run は stamp の更新を省く。
- tmp-patrol は一時領域の使用率と古いキャッシュを調べる。Linux で --apply を明示した場合のみ削除し log に記録する。既知のキャッシュ以外は高使用率でも extra_cache_prefixes に明記したものに限定する。無差別な一時ファイル削除は移植しない。
- beeper はローカルの CLI から未読数を取得する。client、state、ignore_file、ignore を指定する。--dry-run は前回値を更新しない。
- gmail-watch は複数の受信箱で重複と除外条件を調べる。mail-sheet はメールから一覧表の行を組み立てて既存リンクと比較する。どちらも引数なしでは読み取りのみ。--apply は転送または追記を伴う。転送では登録した送信元アカウント、宛先、送信元ドメインの検証が必要。追記では数式の評価を防ぐため RAW を使う。外部処理の結果が不明な場合は pending ファイルを保留し、サービス側の受領確認まで再試行しない。

認証が必要なジョブは、承認する JSON の refs に、環境変数名をキー、保管庫内の項目名とフィールド ID をスラッシュでつないだ文字列を値として置く。実行サービスに AW_V2_VAULT を指定し、専用の opsa run で対象プロセスだけに注入する。メール用は AW_V2_GMAIL_ にアカウントキーの大文字を続ける。転送は AW_V2_CHATWORK_TOKEN、表の追記は AW_V2_SHEETS_TOKEN、未読監視は BEEPER_ACCESS_TOKEN を使う。環境変数名はツールごとに制限する。実際の保管庫名や参照、宛先、資格情報を公開設定に含めない。

- zoom-notes は AW_V2_ZOOM_ACCESS でノートを取得する。root 以下の移動済みファイルも照合する。--apply 時に保存時のハッシュを確認できない既存ファイルは上書きしない。標準の --dry-run は更新用トークンを消費しない。
- temperature はセンサーの欠測、通信途絶、しきい値超過を区別する。--dry-run は通知や履歴更新を行わない。--apply では送信先ごとに受領を記録し、過熱時には Chatwork の送信者も照合する。
- settlement は --dry-run で保存済みの清算値と再計算した結果を照合する。通常時刻の --cron で公開データを取得して監視状態を更新する。発注機能は持たない。
- chat-watch は同期済みの Chatwork キャッシュを読み取り専用で開く。databases に SQLite ファイルの絶対パス、rooms に対象ルーム、account に自分のアカウント、cursor に読み取り位置を指定する。mode が direct なら宛先と返信を、room なら自分と削除済みを除く全投稿を対象にする。room の初回は最新位置から開始する。--dry-run は件数と位置の変化のみを表示する。--apply は label と対象本文を標準出力へ書き出すため、出力先を保護し、既存の同期処理とカーソルの所有者を確認する。

### Google の認証更新と通知経路の確認

Gmail と Sheets では、既存のアクセストークン用変数の代わりにその名前の末尾へ _REFRESH を付けた変数と、AW_V2_GOOGLE_CLIENT_ID、AW_V2_GOOGLE_CLIENT_SECRET を opsa 経由で渡せる。両方式を併用した場合は処理を中断する。アクセストークンはメモリ上で使い、その都度 Google の固定エンドポイントへ更新を要求する。Gmail は各受信箱のアドレスを照合して最大4件を並列に処理する。アカウントキーは大文字変換後も一意にし、末尾の _REFRESH は使わない。

temperature の --check-slack は Bot 認証と通知先の参加状態を照合する。本文送信や状態更新は行わない。過熱通知の一方で受領確認に失敗しても、もう一方は試行する。未確認の記録を自動削除せず、再送前に両方の受領状況を確認する。

アカウントごとにクライアントが異なる場合は、アクセストークン変数に _OAUTH を付け、client_id、client_secret、refresh_token を持つ JSON を1つの非表示フィールドから注入できる。複数方式の同時指定は禁止する。アカウントキーの末尾に _OAUTH は使えない。

月次エクスポートの --apply には google_sheets の読み取りに加えて google_sheets_add_tabs を明示的に許可する。既存タブへの追記は google_sheets_append で別に判定する。2つの新規タブの名前と ID を応答と照合し、片方だけ存在する場合や受領を確認できない場合には失敗として扱う。

### Zoom の更新先を切り替える場合

従来の更新処理を停止してから、運用者だけが読み書きできる ~/.local/share/animaworks-v2/job-settings/zoom-rotation.json を作る。vault は保管庫、item は更新専用 API Credential の ID、title はその項目名、client は OAuth アプリの Login 項目 ID、writer は更新権限を持つサービスアカウント項目の ID とする。更新先には他のフィールドを持たせない。参照先は運用者が管理し、モデルが書き換えられる場所に置かない。

zoom-notes の --renew --check は認証更新と読み取り試験を行う。ノートは書き換えないが更新トークンは交代する。--renew --apply は同じ認証更新後に同期する。専用項目の更新確認に失敗したら再実行を止め、保管庫の履歴と認可状態を確認する。旧トークンをコピーし直して再試行しない。

### 定刻の実行記録を確認する

cron-evidence は profile に対象のプロファイルディレクトリ、slot にタイムゾーン付きの予定日時、tool に対象の aw-job サブコマンドを指定する。対象日の activity_log を読み、予定から10分間に終了した該当コマンドの件数と終了コード0の件数を返す。業務は起動しない。1件のみ、かつ終了コード0の場合だけ検査が成功する。外部の受領と成果物は別途確認する。

### 保存結果の照合

`aw-job artifact-evidence CONFIG` は定刻実行後のファイルだけを読み取る。設定には `slot`（タイムゾーン付きの実行予定日時）、`tool`、`settings`（対象ツールの設定）を渡す。log-counts は対象分の集計が1件であること、inventory は当日版と最新版の一致、backend は集計時間帯・保存済みの3集計・状態・サマリー、crawl は収集日時と取得結果、securityhub は全プロファイルの更新日時と監視状態を調べる。後続実行で状態が変わる前に照合する。出力に業務本文は含めない。実行の重複や通知先での受領は別途確認する。

`aw-job zoom-notes CONFIG --verify-saved` は対象文書のID、保存ファイル全体と本文のハッシュ、本文の長さを照合する。認証更新や外部通信は行わない。

保存後に追記された文書は `aw-job zoom-notes CONFIG --verify-origin` で原文を検査できる。対象IDと本文を照合し、保存時の末尾改行までの全バイトが記録済みのハッシュと一致する場合のみ `original_verified` が真になる。追記があると `appended_bytes` にその長さが入り、`file_verified` は偽になる。追記の内容や出所は判定しない。ファイル全体の一致を要求する `--verify-saved` と更新時の上書き防止は追記があれば引き続き失敗する。どちらの検査も本文を表示せず、保存ファイルと台帳を変更しない。
