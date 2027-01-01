# AnimaWorks v2 の実行と移行

## 最初の起動

Rust stable と Cargo を使う。実行ファイルと `static/` をセットで配布する。別の場所へ移す場合は `AW_V2_STATIC` で静的ファイルの絶対パスを指定する。Web UI 内の一部のライブラリと 3D 素材は外部配信元に接続する。

配布する `static/` は、先に Web UI をまとめておく。JS と CSS が `static/dist/` に入り、iPhone のホーム画面に置いたアプリが端末の控えから開くようになる。

```sh
(cd scripts/web && npm ci && npm run build)
```

- `static/dist/index.html` があればサーバーはそれを使い、なければ `static/index.html` と個々のファイルを使う。UI を書き換えながら試すときは `static/dist/` を消す。
- 版の番号は `static/` の中身から起動時に計算する。ビルドや書き換えのあとはサーバーを起動し直す。利用者の端末は新しい版を裏で受け取り、画面を離れたときに切り替わる。
- iOS の起動時の絵はホーム画面に追加したときに決まる。以前から置いてあるアイコンは、追加し直すと黒や白の画面の代わりに骨組みが出る。

```sh
cargo build --release --locked
bin="$PWD/target/release/animaworks-v2"
umask 077
base=$(mktemp -d)
data="$base/data"
state="$base/state"
mkdir -p "$data/animas/example"
printf '%s\n' '{"model":"openai/example","enabled":true}' > "$data/animas/example/status.json"
printf '%s\n' 'You are a test assistant.' > "$data/animas/example/IDENTITY.md"
AW_V2_STATIC="$PWD/static" "$bin" "$data" "$state" 18503 &
pid=$!
for _ in $(seq 1 100); do
  test -S "$state/api.sock" && break
  sleep 0.1
done
"$bin" client "$state" health
"$bin" client "$state" animas
"$bin" client "$state" scheduler
# デスクトップで開く場合
"$bin" client "$state" web
```

停止時は `health` の running と queued がゼロであることを確認し、`kill -TERM "$pid"` で停止する。STATE は DATA の外に置き、所有者だけにアクセスを許可する。依頼、応答、添付の作業用コピーを含む。同じ STATE を他の DATA に使い回さない。

## 利用範囲

- ローカルの所有者専用。Unix ソケットの権限を持つ人は所有者の操作ができる。Web のログインリンクは 60 秒間に 1 度だけ使用でき、セッションは 1 時間で失効する。外部公開や複数アカウント運用には使わない。
- 本番データを比較するときは空の専用 STATE を用意し、`AW_V2_READ_ONLY=1` で起動する。チャット、管理の書き込み、音声接続、自動実行を止める。ブラウザーの表示状態、セッション、STATE 内の台帳は作成される。既存サーバーを止める前に本番の書き込み先を共有しない。
- `client STATE chat NAME THREAD REQUEST_ID` は本文を標準入力から受け取る。task、dm、heartbeat、cron も同形式。独立したスレッドを並列に処理し、同じ担当の同じスレッドは順序を守る。並列数は `AW_V2_PARALLEL` で 1〜128、既定は 12。dm はローカルの依頼。外部に自動配信しない。
- 同じ依頼 ID と内容の再送は一度だけ処理する。中断された依頼は uncertain とし、外部への作用を確認するまでそのスレッドを止める。`client STATE events` と `client STATE event ID` で確認する。
- `client STATE history NAME THREAD` は既存ファイルと新しい会話を表示する。旧履歴をモデルに渡すには `AW_V2_CONTEXT=legacy` を明示する。旧形式の全履歴を書き戻す機能はない。
- `codex/` と `claude-` のモデルは利用者が準備した CLI を呼ぶ。プロファイルの権限設定がある場合、Codex の直接シェルとアプリ連携を抑止する。作業ディレクトリは OS ユーザーの隔離を保証しない。
- `openai/` はローカルの互換 HTTP サーバーを利用できる。例として `AW_V2_OPENAI_BASE=http://127.0.0.1:8080/v1` を起動時に設定する。明示指定した HTTPS エンドポイントにも対応する。必要な鍵は実行時の環境に注入し、リポジトリに保存しない。ツールは作業ディレクトリ内のテキスト読み取りと新規作成に限定する。
- `client STATE public-probe SERVICE` は discord、google_calendar、google_tasks の公開メタデータと保護された一覧の匿名アクセス拒否を検査する。アカウント内操作の成功を意味しない。

## 定期処理の移行

```sh
"$bin" bridge inventory "$data"
"$bin" bridge plan "$data"
"$bin" bridge audit "$data"
```

inventory はコマンド本文を出さず、明示的な旧ランタイム参照と要確認のシェルなどを分類する。静的な一次検査なので、別のスクリプトやリモート実行先は個別に確認する。plan は次回時刻と定義のダイジェスト、audit は直近 35 日間の活動記録も返す。出力に業務名を含むため共有先に注意する。

1. 復元試験済みのバックアップを用意する。既存の時計を停止し、進行中の仕事を確認する。プロセスの自動再起動にも注意する。v2 は既存の server.pid と専用ロックを検査する。
2. 内容、実行環境、呼び出し先を確認したコマンドだけを STATE/commands.allow に SHA-256 で 1 行ずつ登録する。コマンドは OS ユーザーの権限で動作する。既に DATA/run/cron-v2/enabled/NAME が存在する場合、同じディレクトリ階層の cron-v2/approved にも定義の承認が必要。LLM cron は担当の自動化を有効にすると実行対象になる。
3. `AW_V2_AUTO` に担当をカンマ区切りで指定する。既定は空。さらに `AW_V2_LEGACY_WRITES=1` を設定した場合のみ、旧受信箱と既存タスク台帳の対象レコードを処理する。最初は合成データで試す。旧タスクの TASK_DONE はモデルの申告であり、成果物の検収が別途必要。
4. Rust の時計と外部の定刻通知アダプターは DATA/run/cron-v2/dispatch.sqlite3 で担当、業務名、予定分を照合する。通知元は一つだけにする。定刻を過ぎた未起動処理や結果不明の処理を自動でやり直さない。
5. 既存の enabled と approved を持つ移行環境では `bridge reconcile DATA` で有効化以降の活動記録を照合する。`AW_V2_REPORT` を指定すると個別の業務名と実行結果を含む HTML を定期更新する。外部受領は別に確認する。
6. 切り戻しは新しい受付を止めて処理中の仕事を確認し、同一時刻を二重処理しない状態で旧版を再開する。送信や更新をデータの復元だけで再実行しない。

## 再現試験

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
docker build -t animaworks-v2:local .
```

標準試験は合成データとローカルのモデル代替サーバーを使う。Docker イメージの実行時には利用するモデル接続や個別の CLI を別途用意する。任意の `bash tests/live.sh` と `bash tests/legacy.sh` は認証済み Codex CLI の利用枠を消費し、一時ディレクトリにテスト結果を残す。

`bash tests/image.sh` はネットワークを切った配布イメージで Python、pip、uv の不在と起動・停止を確認する。ブラウザー試験には Node.js、playwright-core と Chromium が必要。

```sh
cargo build --locked
CHROME=/path/to/chromium node tests/browser.cjs
```

macOS で音声も試す場合は実行前に `AW_V2_WHISPER_BIN` に whisper.cpp の whisper-cli、`AW_V2_WHISPER_MODEL` に日本語対応モデルの絶対パスを設定する。合成入力には say の Kyoko を使う。

接続確認の環境変数は `AW_V2_GITHUB_TOKEN`、`AW_V2_SLACK_TOKEN`、`AW_V2_CHATWORK_TOKEN`、`AW_V2_GMAIL_TOKEN`、`AW_V2_DISCORD_TOKEN`、`AW_V2_GOOGLE_CALENDAR_TOKEN`、`AW_V2_GOOGLE_TASKS_TOKEN`。利用するサービスだけを実行環境に渡す。未設定の場合は未接続として扱う。認証済みの読み取り確認だけでは書き込みの成功は保証できない。

## 旧版と動作が異なる箇所

- ロール変更では、既存の権限、接続先、モデルを維持する。権限とモデルは各専用の操作で変更する。権限の保存には commands と external_tools の両方が必要。
- Web はローカル所有者用。掲示板は閲覧のみ。履歴の表示範囲には上限があり、活動のグループ表示は 1 イベント単位。利用状況はローカルで完了した件数とコマンド数を集計する。プロバイダーの残り利用枠は取得しない。
- 添付の保存、取得、Office 文書の構造プレビューと、モデルが添付内容を解釈できるかは別の検査項目。HTTP モデルのファイルツールは UTF-8 テキストを 64,000 バイトずつ取得する。画像認識と任意のバイナリ解析は保証しない。
- 音声の連続会話には whisper.cpp と macOS の say が必要。Linux の標準イメージには音声モデルも合成器も含まれない。
- 外部ツールの認可は対応済みの操作に限定する。未知の操作、権限データの破損、対応外の設定では旧版と結果が異なることがある。期限付きの返信許可を前提とする業務は移行前に個別に確認する。

## エージェント用のタスク・メモリ操作

AW_V2_AGENT_TOOLS が未設定なら追加の権限を与えない。read では list_tasks と read_memory_file を利用できる。managed では update_task による保留理由の記録と再開、write_memory_file による Markdown の作成・追記を追加する。旧版の起動中は書き込めない。プロファイルの読み直しに失敗した場合も拒否する。

Codex と Claude には stdio MCP、OpenAI 互換経路には関数呼び出しで同じ処理を提供する。起動時に担当を固定し、引数で他人の担当名を指定できない。CLI で接続する場合は animaworks-v2 mcp PROFILE read を使用する。ローカルの所有者用であり、外部公開しない。保留の更新は、別の試行が実行中のタスクや完了済みタスクには使えない。待機解除は時刻、タスクの終了、送信者またはスレッドが一致する新着メッセージを確認する。実行入力のないタスクには再確認用の記録を残す。

実サービスで利用する前に、対象プロファイルの権限とモデルへの送信範囲を確認する。チャット経由で受け取った指示だけで結果を確定しない。タスクの自動実行と、保留を登録するツールは別の機能である。既存の自動実行の TASK_DONE 判定には、モデルの自己申告以外の検収が必要。

managed でローカル成果物の自動検収を行うには、タスク作成元が input_json の expected_sha256 に作業ディレクトリ直下のファイル名と期待する SHA-256 の組を指定する。1〜16 ファイル、各 16 MiB 以下の通常ファイルだけを扱う。すべての一致と最終行 TASK_DONE の両方が必要。指定なし、欠落、不一致、リンクの場合は pending と needs_review を記録する。外部受領が必要な業務はファイル一致だけで検収できないため、自動検収を指定しない。managed 以外は従来の終了条件を維持する。

## 本番切替前の確認

`animaworks-v2 bridge preflight DATA STATE` は実行や送信を行わず、現在の担当別の指示読込、実行中の件数、タイマーと実行入力の整合、候補の commands.allow と既存の承認、権限、定義を点検する。STATE は実在する絶対パスで指定する。JSON の not_verified は別の証跡が必要な項目。終了コード0は点検処理の成功だけを表す。旧版の稼働中、未終了の処理がある場合、実行環境・通知先の照合が終わっていない場合には切り替えない。

担当別の `clock` は旧版が最後に登録した名前と時刻式を読み取り、Rust の有効な定義と照合する。`unmatched`、`old_only`、`duplicates`、`rejected` があれば差分を調べる。`running` は旧時計で実行中の件数、`occupied_now` は現在の定刻に旧時計の実行記録と衝突する件数。切替後も旧版が同じ分に開始・再開した定期処理や、終了を確認できない実行中の処理は起動しない。旧版の記録がない場合、登録や完了の証拠にはできない。

- 各実行で AGENTS.md と specialty_prompt.md があれば読み直す。リンク、読取拒否、128 KiB を超えるファイルでは実行を止める。
- managed の schedule_recheck は自分の未解決の task_id とタイムゾーン付きの未来時刻 until を受け付ける。元案件の入力を再実行せず、独立した確認用の入力とタイマーを一括保存する。同じ時刻と元IDは同じ予約になる。list_tasks の execution で登録を再確認する。対象担当が AW_V2_AUTO に含まれ、AW_V2_LEGACY_WRITES=1 である必要がある。再確認のツール権限は読取に限定。検収は別途行う。
- managed の send_internal は同一 DATA の有効な担当間のみ。既定拒否。所有者が DATA/run/internal-v2.allow（所有者のみ読書き可能な通常ファイル）に送信者、受信者、report または question を半角空白で区切って1行ずつ許可した場合に限る。受信箱は事前に存在する必要がある。送信側の引数は to、intent、thread_id、request_id、content。同じ送信者と宛先では request_id を再送にも使う。本文変更時は拒否する。queued は受信箱への記録を示す。処理済みへの移動、担当による確認、外部受領とは別に扱う。担当間の経路と情報範囲を検証するまで許可しない。

## チャットの自動コンパクション

最後の応答から55分たったチャットのスレッドを要約する。Claude の1時間のプロンプトキャッシュが切れる直前に当たる。Heartbeat、cron、inbox、タスクは対象外。

| モード | 要約の方法 | 自動で実行する条件 |
|---|---|---|
| S（Claude） | スレッドのセッションの中で CLI の `/compact` を実行する | セッションが5万トークン以上 |
| A・C・X・Y | 会話履歴の古い発言を補助モデル（`episode_summary`）で要約する。これらのエンジンは発言ごとに新しいセッションを始め、履歴をプロンプトで受け取る | 発言が15件を超える |

- 最後の応答時刻は `animas/<名前>/state/chat_idle/<スレッド>.json` に残すので、再起動しても引き継ぐ。24時間を超えて放置したスレッドは対象外。1回の放置につき試行は1回。
- チャットの `/compact` は同じ処理をその場で行う。長さの条件は無い。
- Claude のセッションが20万トークン、または `context_absolute_ceiling` に達しているときは、次の発言の前に要約する。要約に失敗し、かつ `context_absolute_ceiling` に達しているときだけセッションを破棄する。
- 失敗しても会話は変わらない。成功した記録は activity log の `idle_compaction`、`manual_compaction`、`context_limit_compaction`。

## 継続モード（ゴール）

トップレベルの担当は、長期のゴールを `DATA/goals/<担当>/<goal_id>/` に保存して進める。ゴールはチャットのスレッド `goal-<goal_id>` を使い、履歴が失われても `goal.json` と `events.jsonl` だけで次のターンを始められる。作業を進められる間は `active`、待ちだけが残ったら `waiting`、人が止めたら `paused`、達成の報告を検収するまで `review`、人が閉じたら `closed` になる。

| 状態 | 意味 | 次に動く条件 |
|---|---|---|
| active | 今すぐ進められる | 前のターンから5秒あければ次のターンを始める。失敗時は `retry_at` まで待つ |
| waiting | 待ちだけが残っている | メッセージ、タスクの終了、時刻、期限、ファイルの変化、または再確認の時刻 |
| paused | 人が止めた | 人が再開するまで自分では動かない。人が目標の会話で話しかければ答える。メッセージは溜め続ける |
| review | アニマが達成を報告した | 人が閉じるか差し戻すまで自分では動かない。人が目標の会話で話しかければ答える |
| closed | 人が閉じた | 以後のメッセージは通常の受信箱へ戻る |

- 設定は `DATA/config.json` の `continuous_mode`。`enabled`、`check_interval_minutes`（既定60）、`max_active_goals`（担当あたり同時に進める数、既定1で残りは `queued`）、`max_turns_without_progress`（既定3）、`max_revisit_hours`（既定24）、`allow_model_fallback`（既定 false）を指定できる。
- 待ちの期限や時刻が先でも、最後のターンから `max_revisit_hours` までに一度は見直す。時刻の無い `waiting` は1時間、2時間、4時間と倍にしながら `max_revisit_hours` まで見直す。新しい証拠があれば再び1時間から数え直す。進捗の無いターンが上限に達すると `stalled` として同じ間隔で見直す。
- ターンが `update_goal` を呼ばずに終わったら同じスレッドでもう一度だけ報告を求め、それでも無ければ `no_report` で待つ。モデルの失敗・利用枠の上限は1、5、15、60分の順に待ち、既知のリセット時刻があればその時刻までモデルを呼ばない。サーバー起動時に `turn` が残っていれば、直前のターンが途中で切れたとして復旧し、副作用を確認してから繰り返すよう指示する。
- ターンの使用量は `goal.usage` と `turn_finished` の記録に残す。待機中の確認は `check_quiet` を最後の1件にまとめ、何も起きない間にファイルを増やさない。人が止めた・閉じた場合、実行中のターンを中断し、渡し終えていないメッセージは未読のまま次のターンへ回す。
- ゴールの一覧と操作は Web API の `/api/goals` と `/api/goals/{担当}/{id}`、`/action` を使う。編集と状態変更の権限は人間にあり、アニマは人間の発言があるターン中だけツールから変更できる。ただし `trust_localhost` が有効なら、同じマシンのプロセスからの Web API の操作は人間の操作として扱われる（チャットなどほかの Web API と同じ）。ゴールがある担当の受信箱とハートビートには、ゴールの題名と状態だけを一行ずつ添える。

## サブエージェントと Bash の制限

- モード S の anima は `Agent` ツールでサブエージェントを起動できる。前面でだけ動き、結果はツールの戻り値で届く。フック・拒否リスト・サンドボックス・環境変数は親と同じものが効く。サブエージェントの中からの起動はできない。トークンは親の回の使用量に含まれる。
- Bash で何を許すかは各エンジンの標準に任せる。AnimaWorks が足すのは、`permissions.global.json` と anima の `permissions.json` の `commands.deny` に書いた拒否リストだけ。S・C・X・Y は実行前のフック、A は実行時に、同じ判定を使う。サブエージェントにも効く。
- 他の anima のフォルダへの書込みは、`Write`・`Edit` では拒否するが、Bash では止めない。Bash でも止めたい場所は `file_roots_denied` に書く。
- `file_roots_denied` は、S は Bash ごと、Y は CLI 全体を macOS の Seatbelt で囲み、C と X は CLI のサンドボックスに渡す。
- 出力の上限も各エンジンの標準に従う。S は `status.json` の `bash_max_output_chars` で anima ごとに変えられる。上限を超えた出力は先頭約2KBだけを見せ、全文は CLI がファイルに残す。
- 取り組みは open が10件まで。waiting は数えない。
