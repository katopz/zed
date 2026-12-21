# 043 — Workspace navigation and continuation admission

Snapshot of the root workspace at `2503f4cac1`. Use the package links for feature
and target definitions. Nested workspaces and automatically discovered binaries
are outside this inventory.

## Where a continuation can stop

1. The [census](../crates/agent_mail/src/census.rs) counts active top-level
   threads separately for Codex, Claude and native GLM across all windows.
   Each lane has its own cap (issue 144, default 2 + 2 + 2). Dormant waiters,
   subagents, custom external agents, verdict reviewer sessions
   (`PriceClass::Verdict`, registered by `request_verdict`) and the thread
   answering the `boss` inbox (`PriceClass::Boss`) consume no slots; they stay
   listed in the snapshot. The mail bridge never parks a boss wake on the cap.
2. For automatic overflow, [provider routing](../crates/agent_mail/src/provider_route.rs)
   ranks installed providers. [Admission](../crates/agent_ui/src/auto_prompt/continuation_cap.rs)
   checks the selected provider's capacity. A full GLM lane can still hand off
   to Codex. Manual forks and subagents keep their original agent.
3. [auto_prompt](../crates/auto_prompt/src/auto_prompt.rs) decides whether to
   resume. Admission alone does not guarantee another turn. In the journal,
   inspect the gate, decision, session and applicant on the same row.
4. [Codex mail delivery](../crates/agent_ui/src/codex_mail.rs) separately
   resumes eligible idle views when job results arrive. A delivery-only
   address may retain mail until a matching view exists.

Issue 142 introduced the earlier policy in `92abd3f853`. Issue 143 extended
provider routing to automatic overflow in `349dbcbeae`.

### Settings (issue 144, `df02a0a701`)

`~/.config/zed/auto_prompt.json`; the env mirror wins over the file.

| key | env | default | meaning |
|---|---|---|---|
| `max_active_continuation_threads` | `ZED_AUTO_PROMPT_MAX_ACTIVE_CONTINUATION_THREADS` | 2 | shared fallback for any lane without its own row; `0` = unlimited |
| `max_active_continuation_threads_glm` | `…_GLM` | shared key | Zed-native lane |
| `max_active_continuation_threads_codex` | `…_CODEX` | shared key | Codex lane |
| `max_active_continuation_threads_claude` | `…_CLAUDE` | shared key | Claude lane |
| `route_usage_threshold_left` | `ZED_AUTO_PROMPT_ROUTE_USAGE_THRESHOLD_LEFT` | 0.75 | route prefers Codex, then Claude, while at least this fraction of the provider's window is LEFT (used < 1 − left); otherwise GLM. Zed publishes it as `route_threshold_used` in `provider_usage.json`, so `agent-mail` readers route on the same number |

Row-7 verdict (issue 144 T5, Claude verdict 2026-12-21): "no cap for the
default trigger agent" means the routing chain plus the configurable 75 %-left
threshold, reading (b). Routing never refuses: GLM is always eligible. Reading
(a), admitting the default-trigger successor past its lane cap, was rejected
because every overflow handoff and boss re-fire goes through that path. Under
(a) the per-lane caps (rows 1–3) would throttle almost nothing. The two
recovery-critical roles are exempt by declared class instead (boss, verdict).

## Explicit binary targets

| Binary | Package |
|---|---|
| `agent-mail` | [agent_mail](../crates/agent_mail/Cargo.toml) |
| `auto_update_helper` | [auto_update_helper](../crates/auto_update_helper/Cargo.toml) |
| `bwrap_test_helper` | [sandbox](../crates/sandbox/Cargo.toml) |
| `cli` | [cli](../crates/cli/Cargo.toml) |
| `collab` | [collab](../crates/collab/Cargo.toml) |
| `docs_preprocessor` | [docs_preprocessor](../crates/docs_preprocessor/Cargo.toml) |
| `ep` | [edit_prediction_cli](../crates/edit_prediction_cli/Cargo.toml) |
| `eval-cli` | [eval_cli](../crates/eval_cli/Cargo.toml) |
| `fleet-web` | [fleet_web](../crates/fleet_web/Cargo.toml) |
| `perf` | [perf](../tooling/perf/Cargo.toml) |
| `project_benchmarks` | [project_benchmarks](../crates/project_benchmarks/Cargo.toml) |
| `remote_server` | [remote_server](../crates/remote_server/Cargo.toml) |
| `wsl_sandbox_test_helper` | [sandbox](../crates/sandbox/Cargo.toml) |
| `zed` | [zed](../crates/zed/Cargo.toml) |
| `zed-agentd` | [agentd](../crates/agentd/Cargo.toml) |
| `zed-extension` | [extension_cli](../crates/extension_cli/Cargo.toml) |
| `zed_visual_test_runner` | [zed](../crates/zed/Cargo.toml) |
| `zed_war_room_activity_bar` | [zed](../crates/zed/Cargo.toml) |

## Workspace packages

### A

[acp_thread](../crates/acp_thread/Cargo.toml),
[acp_tools](../crates/acp_tools/Cargo.toml),
[action_log](../crates/action_log/Cargo.toml),
[activity_indicator](../crates/activity_indicator/Cargo.toml),
[agent](../crates/agent/Cargo.toml),
[agent_acp_server](../crates/agent_acp_server/Cargo.toml),
[agent_board](../crates/agent_board/Cargo.toml),
[agent_mail](../crates/agent_mail/Cargo.toml),
[agent_servers](../crates/agent_servers/Cargo.toml),
[agent_settings](../crates/agent_settings/Cargo.toml),
[agent_skills](../crates/agent_skills/Cargo.toml),
[agent_ui](../crates/agent_ui/Cargo.toml),
[agent_ui_benchmarks](../crates/agent_ui_benchmarks/Cargo.toml),
[agentd](../crates/agentd/Cargo.toml),
[ai_onboarding](../crates/ai_onboarding/Cargo.toml),
[anthropic](../crates/anthropic/Cargo.toml),
[askpass](../crates/askpass/Cargo.toml),
[assets](../crates/assets/Cargo.toml),
[audio](../crates/audio/Cargo.toml),
[auto_prompt](../crates/auto_prompt/Cargo.toml),
[auto_update](../crates/auto_update/Cargo.toml),
[auto_update_helper](../crates/auto_update_helper/Cargo.toml),
[auto_update_ui](../crates/auto_update_ui/Cargo.toml),
[aws_http_client](../crates/aws_http_client/Cargo.toml)

### B

[bedrock](../crates/bedrock/Cargo.toml),
[bench_metrics](../crates/bench_metrics/Cargo.toml),
[benchmarks](../crates/benchmarks/Cargo.toml),
[breadcrumbs](../crates/breadcrumbs/Cargo.toml),
[buffer_diff](../crates/buffer_diff/Cargo.toml)

### C

[call](../crates/call/Cargo.toml),
[call_hierarchy](../crates/call_hierarchy/Cargo.toml),
[channel](../crates/channel/Cargo.toml),
[cli](../crates/cli/Cargo.toml),
[client](../crates/client/Cargo.toml),
[clock](../crates/clock/Cargo.toml),
[cloud_api_client](../crates/cloud_api_client/Cargo.toml),
[cloud_api_types](../crates/cloud_api_types/Cargo.toml),
[cloud_llm_client](../crates/cloud_llm_client/Cargo.toml),
[codestral](../crates/codestral/Cargo.toml),
[collab](../crates/collab/Cargo.toml),
[collab_ui](../crates/collab_ui/Cargo.toml),
[collections](../crates/collections/Cargo.toml),
[command_palette](../crates/command_palette/Cargo.toml),
[command_palette_hooks](../crates/command_palette_hooks/Cargo.toml),
[compliance](../tooling/compliance/Cargo.toml),
[component](../crates/component/Cargo.toml),
[component_preview](../crates/component_preview/Cargo.toml),
[context_server](../crates/context_server/Cargo.toml),
[copilot](../crates/copilot/Cargo.toml),
[copilot_chat](../crates/copilot_chat/Cargo.toml),
[crashes](../crates/crashes/Cargo.toml),
[credentials_provider](../crates/credentials_provider/Cargo.toml)

### D

[dap](../crates/dap/Cargo.toml),
[dap_adapters](../crates/dap_adapters/Cargo.toml),
[db](../crates/db/Cargo.toml),
[debug_adapter_extension](../crates/debug_adapter_extension/Cargo.toml),
[debugger_tools](../crates/debugger_tools/Cargo.toml),
[debugger_ui](../crates/debugger_ui/Cargo.toml),
[deepseek](../crates/deepseek/Cargo.toml),
[derive_refineable](../crates/refineable/derive_refineable/Cargo.toml),
[dev_container](../crates/dev_container/Cargo.toml),
[diagnostics](../crates/diagnostics/Cargo.toml),
[docs_preprocessor](../crates/docs_preprocessor/Cargo.toml)

### E

[edit_prediction](../crates/edit_prediction/Cargo.toml),
[edit_prediction_cli](../crates/edit_prediction_cli/Cargo.toml),
[edit_prediction_context](../crates/edit_prediction_context/Cargo.toml),
[edit_prediction_metrics](../crates/edit_prediction_metrics/Cargo.toml),
[edit_prediction_types](../crates/edit_prediction_types/Cargo.toml),
[edit_prediction_ui](../crates/edit_prediction_ui/Cargo.toml),
[editor](../crates/editor/Cargo.toml),
[editor_benchmarks](../crates/editor_benchmarks/Cargo.toml),
[encoding_selector](../crates/encoding_selector/Cargo.toml),
[env_var](../crates/env_var/Cargo.toml),
[etw_tracing](../crates/etw_tracing/Cargo.toml),
[eval_cli](../crates/eval_cli/Cargo.toml),
[eval_utils](../crates/eval_utils/Cargo.toml),
[explorer_command_injector](../crates/explorer_command_injector/Cargo.toml),
[extension](../crates/extension/Cargo.toml),
[extension_cli](../crates/extension_cli/Cargo.toml),
[extension_host](../crates/extension_host/Cargo.toml),
[extension_suggest](../crates/extension_suggest/Cargo.toml),
[extensions_ui](../crates/extensions_ui/Cargo.toml)

### F

[feature_flags](../crates/feature_flags/Cargo.toml),
[feature_flags_macros](../crates/feature_flags_macros/Cargo.toml),
[feedback](../crates/feedback/Cargo.toml),
[file_content](../crates/file_content/Cargo.toml),
[file_finder](../crates/file_finder/Cargo.toml),
[file_icons](../crates/file_icons/Cargo.toml),
[fleet_web](../crates/fleet_web/Cargo.toml),
[fs](../crates/fs/Cargo.toml),
[fs_benchmarks](../crates/fs_benchmarks/Cargo.toml),
[fuzzy](../crates/fuzzy/Cargo.toml),
[fuzzy_nucleo](../crates/fuzzy_nucleo/Cargo.toml)

### G

[git](../crates/git/Cargo.toml),
[git_hosting_providers](../crates/git_hosting_providers/Cargo.toml),
[git_ui](../crates/git_ui/Cargo.toml),
[git_ui_core](../crates/git_ui_core/Cargo.toml),
[go_to_line](../crates/go_to_line/Cargo.toml),
[google_ai](../crates/google_ai/Cargo.toml),
[gpui](../crates/gpui/Cargo.toml),
[gpui_apple](../crates/gpui_apple/Cargo.toml),
[gpui_ios](../crates/gpui_ios/Cargo.toml),
[gpui_linux](../crates/gpui_linux/Cargo.toml),
[gpui_macos](../crates/gpui_macos/Cargo.toml),
[gpui_macros](../crates/gpui_macros/Cargo.toml),
[gpui_platform](../crates/gpui_platform/Cargo.toml),
[gpui_shared_string](../crates/gpui_shared_string/Cargo.toml),
[gpui_tokio](../crates/gpui_tokio/Cargo.toml),
[gpui_util](../crates/gpui_util/Cargo.toml),
[gpui_web](../crates/gpui_web/Cargo.toml),
[gpui_wgpu](../crates/gpui_wgpu/Cargo.toml),
[gpui_windows](../crates/gpui_windows/Cargo.toml),
[grammars](../crates/grammars/Cargo.toml)

### H

[hang_telemetry](../crates/hang_telemetry/Cargo.toml),
[html_to_markdown](../crates/html_to_markdown/Cargo.toml),
[http_client](../crates/http_client/Cargo.toml),
[http_client_tls](../crates/http_client_tls/Cargo.toml),
[http_proxy](../crates/http_proxy/Cargo.toml)

### I

[icons](../crates/icons/Cargo.toml),
[image_viewer](../crates/image_viewer/Cargo.toml),
[input_latency_ui](../crates/input_latency_ui/Cargo.toml),
[inspector_ui](../crates/inspector_ui/Cargo.toml),
[install_cli](../crates/install_cli/Cargo.toml)

### J

[journal](../crates/journal/Cargo.toml),
[json_schema_store](../crates/json_schema_store/Cargo.toml)

### K

[keymap_editor](../crates/keymap_editor/Cargo.toml)

### L

[language](../crates/language/Cargo.toml),
[language_core](../crates/language_core/Cargo.toml),
[language_detection](../crates/language_detection/Cargo.toml),
[language_extension](../crates/language_extension/Cargo.toml),
[language_model](../crates/language_model/Cargo.toml),
[language_model_core](../crates/language_model_core/Cargo.toml),
[language_models](../crates/language_models/Cargo.toml),
[language_models_cloud](../crates/language_models_cloud/Cargo.toml),
[language_onboarding](../crates/language_onboarding/Cargo.toml),
[language_selector](../crates/language_selector/Cargo.toml),
[language_tools](../crates/language_tools/Cargo.toml),
[languages](../crates/languages/Cargo.toml),
[line_ending_selector](../crates/line_ending_selector/Cargo.toml),
[livekit_api](../crates/livekit_api/Cargo.toml),
[livekit_client](../crates/livekit_client/Cargo.toml),
[llama_cpp](../crates/llama_cpp/Cargo.toml),
[lmstudio](../crates/lmstudio/Cargo.toml),
[lsp](../crates/lsp/Cargo.toml),
[lsp_command_selector](../crates/lsp_command_selector/Cargo.toml),
[lsp_locations](../crates/lsp_locations/Cargo.toml)

### M

[markdown](../crates/markdown/Cargo.toml),
[markdown_preview](../crates/markdown_preview/Cargo.toml),
[menu](../crates/menu/Cargo.toml),
[mermaid_render](../crates/mermaid_render/Cargo.toml),
[migrator](../crates/migrator/Cargo.toml),
[miniprofiler_ui](../crates/miniprofiler_ui/Cargo.toml),
[mistral](../crates/mistral/Cargo.toml),
[multi_buffer](../crates/multi_buffer/Cargo.toml)

### N

[net](../crates/net/Cargo.toml),
[node_runtime](../crates/node_runtime/Cargo.toml),
[notifications](../crates/notifications/Cargo.toml)

### O

[oauth_callback_server](../crates/oauth_callback_server/Cargo.toml),
[ollama](../crates/ollama/Cargo.toml),
[onboarding](../crates/onboarding/Cargo.toml),
[open_ai](../crates/open_ai/Cargo.toml),
[open_path_prompt](../crates/open_path_prompt/Cargo.toml),
[open_router](../crates/open_router/Cargo.toml),
[openai_subscribed](../crates/openai_subscribed/Cargo.toml),
[opencode](../crates/opencode/Cargo.toml),
[outline](../crates/outline/Cargo.toml),
[outline_panel](../crates/outline_panel/Cargo.toml)

### P

[path](../crates/path/Cargo.toml),
[paths](../crates/paths/Cargo.toml),
[perf](../tooling/perf/Cargo.toml),
[picker](../crates/picker/Cargo.toml),
[picker_preview](../crates/picker_preview/Cargo.toml),
[platform_title_bar](../crates/platform_title_bar/Cargo.toml),
[prettier](../crates/prettier/Cargo.toml),
[project](../crates/project/Cargo.toml),
[project_benchmarks](../crates/project_benchmarks/Cargo.toml),
[project_panel](../crates/project_panel/Cargo.toml),
[project_symbols](../crates/project_symbols/Cargo.toml),
[prompt_store](../crates/prompt_store/Cargo.toml),
[proto](../crates/proto/Cargo.toml),
[proxy_handshake](../crates/proxy_handshake/Cargo.toml)

### R

[recent_projects](../crates/recent_projects/Cargo.toml),
[refineable](../crates/refineable/Cargo.toml),
[release_channel](../crates/release_channel/Cargo.toml),
[remote](../crates/remote/Cargo.toml),
[remote_connection](../crates/remote_connection/Cargo.toml),
[remote_server](../crates/remote_server/Cargo.toml),
[repl](../crates/repl/Cargo.toml),
[reqwest_client](../crates/reqwest_client/Cargo.toml),
[rig_panel](../crates/rig_panel/Cargo.toml),
[rope](../crates/rope/Cargo.toml),
[rpc](../crates/rpc/Cargo.toml)

### S

[sandbox](../crates/sandbox/Cargo.toml),
[scheduler](../crates/scheduler/Cargo.toml),
[schema_generator](../crates/schema_generator/Cargo.toml),
[search](../crates/search/Cargo.toml),
[session](../crates/session/Cargo.toml),
[settings](../crates/settings/Cargo.toml),
[settings_content](../crates/settings_content/Cargo.toml),
[settings_json](../crates/settings_json/Cargo.toml),
[settings_macros](../crates/settings_macros/Cargo.toml),
[settings_profile_selector](../crates/settings_profile_selector/Cargo.toml),
[settings_ui](../crates/settings_ui/Cargo.toml),
[shell_command_parser](../crates/shell_command_parser/Cargo.toml),
[sidebar](../crates/sidebar/Cargo.toml),
[snippet](../crates/snippet/Cargo.toml),
[snippet_provider](../crates/snippet_provider/Cargo.toml),
[snippets_ui](../crates/snippets_ui/Cargo.toml),
[sqlez](../crates/sqlez/Cargo.toml),
[sqlez_macros](../crates/sqlez_macros/Cargo.toml),
[streaming_diff](../crates/streaming_diff/Cargo.toml),
[sum_tree](../crates/sum_tree/Cargo.toml),
[svg_preview](../crates/svg_preview/Cargo.toml),
[syntax_theme](../crates/syntax_theme/Cargo.toml),
[system_specs](../crates/system_specs/Cargo.toml)

### T

[tab_switcher](../crates/tab_switcher/Cargo.toml),
[tabular_data_preview](../crates/tabular_data_preview/Cargo.toml),
[task](../crates/task/Cargo.toml),
[tasks_ui](../crates/tasks_ui/Cargo.toml),
[telemetry](../crates/telemetry/Cargo.toml),
[telemetry_events](../crates/telemetry_events/Cargo.toml),
[terminal](../crates/terminal/Cargo.toml),
[terminal_view](../crates/terminal_view/Cargo.toml),
[text](../crates/text/Cargo.toml),
[theme](../crates/theme/Cargo.toml),
[theme_extension](../crates/theme_extension/Cargo.toml),
[theme_importer](../crates/theme_importer/Cargo.toml),
[theme_selector](../crates/theme_selector/Cargo.toml),
[theme_settings](../crates/theme_settings/Cargo.toml),
[time_format](../crates/time_format/Cargo.toml),
[title_bar](../crates/title_bar/Cargo.toml),
[toolchain_selector](../crates/toolchain_selector/Cargo.toml)

### U

[ui](../crates/ui/Cargo.toml),
[ui_input](../crates/ui_input/Cargo.toml),
[ui_macros](../crates/ui_macros/Cargo.toml),
[ui_prompt](../crates/ui_prompt/Cargo.toml),
[util](../crates/util/Cargo.toml),
[util_macros](../crates/util_macros/Cargo.toml)

### V

[vim](../crates/vim/Cargo.toml),
[vim_mode_setting](../crates/vim_mode_setting/Cargo.toml)

### W

[watch](../crates/watch/Cargo.toml),
[web_search](../crates/web_search/Cargo.toml),
[web_search_providers](../crates/web_search_providers/Cargo.toml),
[which_key](../crates/which_key/Cargo.toml),
[windows_resources](../crates/windows_resources/Cargo.toml),
[work_remote](../crates/work_remote/Cargo.toml),
[workspace](../crates/workspace/Cargo.toml),
[worktree](../crates/worktree/Cargo.toml),
[worktree_benchmarks](../crates/worktree_benchmarks/Cargo.toml)

### X

[x_ai](../crates/x_ai/Cargo.toml),
[x_ai_subscribed](../crates/x_ai_subscribed/Cargo.toml),
[xtask](../tooling/xtask/Cargo.toml)

### Z

[zed](../crates/zed/Cargo.toml),
[zed_actions](../crates/zed_actions/Cargo.toml),
[zed_credentials_provider](../crates/zed_credentials_provider/Cargo.toml),
[zed_env_vars](../crates/zed_env_vars/Cargo.toml),
[zed_extension_api](../crates/extension_api/Cargo.toml),
[zed_glsl](../extensions/glsl/Cargo.toml),
[zed_html](../extensions/html/Cargo.toml),
[zed_proto](../extensions/proto/Cargo.toml),
[zed_test_extension](../extensions/test-extension/Cargo.toml),
[zeta_prompt](../crates/zeta_prompt/Cargo.toml),
[zlog](../crates/zlog/Cargo.toml),
[zlog_settings](../crates/zlog_settings/Cargo.toml),
[ztracing](../crates/ztracing/Cargo.toml),
[ztracing_macro](../crates/ztracing_macro/Cargo.toml)
