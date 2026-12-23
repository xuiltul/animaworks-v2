---
name: aw-{{UUID}}
description: AnimaWorks anima
mainAgent: true
subagent: false
commandExecutionPolicy: auto
tools:
- run_command
- command_status
- send_command_input
- view_file
- list_dir
- find_by_name
- grep_search
- write_to_file
- replace_file_content
- multi_replace_file_content
- read_url_content
- search_web
- wait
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
