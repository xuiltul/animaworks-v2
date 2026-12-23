## ツール実行
schedule: */10 * * * *
type: command
tool: notify
args:
  channel: general
  count: 3
skills:
  - skill/a
  - skill/b
trigger_heartbeat: no
