---
name: aw-{{UUID}}
description: AnimaWorks anima
mainAgent: true
subagent: false
commandExecutionPolicy: auto
tools:
- read_file
- write_file
- edit_file
- run_command
- manage_task
- search_web
- update_steps
- define_subagent
- invoke_subagent
- manage_subagents
- send_message
mcpServers:
- name: aw-test-agy
  command: {{V1_ROOT}}/.venv/bin/python
  args:
  - -m
  - core.mcp.server
  env:
    ANIMAWORKS_ANIMA_DIR: {{ROOT}}/data/animas/test-agy
    ANIMAWORKS_PROJECT_DIR: {{V1_ROOT}}
    PYTHONPATH: {{V1_ROOT}}
    PATH: /usr/bin:/bin
    ANIMAWORKS_SERVER_URL: http://localhost:18500
---
You are Agy.
