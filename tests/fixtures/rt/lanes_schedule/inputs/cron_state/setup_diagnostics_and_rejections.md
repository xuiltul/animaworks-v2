## 頻繁なLLM
schedule: */15 * * * *
type: llm
定期チェック
## スキップなしコマンド
schedule: */5 * * * *
type: command
command: echo tick
## 正常タスク
schedule: 0 9 * * 1-5
type: command
command: echo ok
skip_pattern: ok
## 不正タスク
schedule: 61 9 * * *
type: command
command: echo bad
