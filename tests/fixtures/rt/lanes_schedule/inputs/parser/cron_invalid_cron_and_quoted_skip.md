## 不正な cron
schedule: 61 9 * * *
type: command
command: echo bad
## 引用スキップ
schedule: 0 4 * * *
skip_pattern: 'a"b'
