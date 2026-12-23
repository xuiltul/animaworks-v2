## 朝の挨拶
schedule: "0 9 * * *"  # 毎朝
type: command # コマンド
description: 朝の挨拶
command: "echo hello" # 出力
skip_pattern: "hello" # skip
trigger_heartbeat: FALSE # no heartbeat
