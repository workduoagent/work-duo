// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
mod agent;
mod mcp;
mod mcp_oauth;
mod mamba_manager;
mod bun_manager;
mod sandbox_audit;
mod ws_snapshot;
mod fs_helper;
mod fs_scope_grant;
mod host;
mod logging;
mod mcp_server;
mod net;
mod script_cancel;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // 绿色便携运行时管理器：落在 Tauri 资源目录（$RESOURCES）下的 mamba_root / bun_root，交由 Tauri 托管。
    let mamba = mamba_manager::MambaManager::new();
    let bun = bun_manager::BunManager::new();
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_sql::Builder::default().build())
        .plugin(tauri_plugin_store::Builder::new().build()) // store 插件的初始化稍有不同
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(mamba)
        .manage(bun)
        .manage(agent::engine::runtime::AgentRuntime::new())
        .setup(|app| -> Result<(), Box<dyn std::error::Error>> {
            // 统一日志初始化（必须在任何 tracing 宏调用之前）。
            crate::logging::init_logging(app.handle());

            // 数据目录隔离兜底：identifier 决定 %APPDATA%\<identifier>，且由 generate_context! 在编译主
            // crate 时读 TAURI_CONFIG 定死（build.rs 的 set_var 影响不到它），只能靠 `tauri dev --config`
            // 注入。裸跑 `tauri dev` 会漏掉该参数并直接读写生产目录，这里把它喊出来。
            #[cfg(debug_assertions)]
            {
                use tauri::Manager;
                // 与 tauri.conf.json 的生产 identifier 保持一致
                if app.config().identifier == "com.workduo" {
                    tracing::warn!(
                        "[dev] debug 构建仍在用生产 identifier `com.workduo`，本次读写的是生产数据目录；\
                         请用 `npm run tauri`（= tauri dev --config src-tauri/tauri.dev.conf.json）启动"
                    );
                } else if let Ok(dir) = app.path().app_data_dir() {
                    tracing::info!(
                        "[dev] 数据目录已隔离：{}（identifier={}）",
                        dir.display(),
                        app.config().identifier
                    );
                }
            }

            // 开机窗口尺寸兼容（笔记本小屏）：tauri.conf.json 里的 1200×1000 / min 1200×800
            // 在小屏 + 任务栏下会超高（高度直接顶穿任务栏），用户每次都要手动缩小。
            // 这里按当前显示器工作区（系统已扣除任务栏）收敛初始与最小尺寸：
            // 大屏不受影响（仍用配置值），小屏自动缩到可见区内并居中。
            {
                use tauri::{LogicalSize, Manager};
                if let Some(win) = app.get_webview_window("main") {
                    // 窗口所在显示器优先（多屏时跟窗口走），取不到再退主屏
                    let mon = win
                        .current_monitor()
                        .ok()
                        .flatten()
                        .or_else(|| app.primary_monitor().ok().flatten());
                    if let Some(mon) = mon {
                        let sf = mon.scale_factor();
                        // 工作区是物理像素，配置是逻辑像素——按缩放比换算
                        let avail_w = mon.work_area().size.width as f64 / sf;
                        let avail_h = mon.work_area().size.height as f64 / sf;
                        let cfg = app
                            .config()
                            .app
                            .windows
                            .iter()
                            .find(|w| w.label == "main")
                            .cloned();
                        if let Some(cfg) = cfg {
                            let w = cfg.width.min(avail_w).max(320.0);
                            let h = cfg.height.min(avail_h).max(240.0);
                            // 最小尺寸同步收敛：避免 min > 可见区导致无法缩进屏幕
                            let min_w = cfg.min_width.unwrap_or(0.0).min(w);
                            let min_h = cfg.min_height.unwrap_or(0.0).min(h);
                            let _ = win.set_min_size(Some(LogicalSize::new(min_w, min_h)));
                            let _ = win.set_size(LogicalSize::new(w, h));
                            let _ = win.center();
                        }
                    }
                }
            }
            // 后台静默确保 Agent 默认环境（default）存在；失败仅日志，不阻塞启动。
            // 严格延后：先 await DB 连接池就绪闸门，杜绝启动早期组件未就绪导致的空指针 / 连接断裂。
            let handle = app.handle().clone();
            // MCP OAuth2：登记 AppHandle，便于后续把刷新后的 token 回写 mcp_info。
            mcp_oauth::init(handle.clone());
            tauri::async_runtime::spawn(async move {
                if let Err(e) = agent::engine::round_compactor::wait_db_ready(&handle).await {
                    tracing::error!("[startup] DB 就绪等待失败，后台初始化跳过：{e}");
                    return;
                }
                // 孤儿轮次清扫（#4）：上次进程退出遗留的 end_time IS NULL 轮次统一标记终态
                //（此刻必然无在跑任务，置 end_time 即可；只补时间列，内容列诚实保留缺失）。
                match agent::engine::round_compactor::sweep_orphan_rounds(&handle).await {
                    Ok(n) if n > 0 => tracing::info!("[startup] 孤儿轮次清扫：已将 {n} 条 end_time 为空的轮次标记终态"),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("[startup] 孤儿轮次清扫失败：{e}"),
                }
                // S3 批次3（§4.10-3）：小分队启动清扫——上一进程遗留的半终态会话（running/门禁挂起/
                // paused）已无存活协程，收敛为 failed 才允许 Resume 重入。（复查修复 #7：从 api server
                // 启动点解耦到此处，避免与 squad_api_enabled 开关/服务存废耦合。）
                let swept = agent::squad::squad_orchestrator::sweep_stale_squad_sessions(&handle).await;
                if swept > 0 {
                    tracing::info!("[startup] 小分队半终态清扫：{swept} 个会话收敛为 failed");
                }
                // M0 运行身份（AgentStudio 升级）：上一进程遗留的 running 收敛为 blocked。
                // 没有这一步，库里会永远留着一堆"假装还在跑"的行，运行列表的「中断」状态也就无从显示。
                agent::run::sweep_orphan_runs(&handle).await;
                // 拉起小分队定时调度器与 API 触发服务（二者均依赖数据库就绪）。
                agent::squad::squad_scheduler::start_scheduler(handle.clone());
                agent::squad::squad_api_server::start_api_server(handle.clone());
                mcp_server::start_mcp_server(handle.clone());
                if let Err(e) = mamba_manager::ensure_default_env(&handle).await {
                    tracing::error!("[mamba] 默认环境初始化失败：{e}");
                }
                // 沙箱安全配置快照（台账 P0-3）：启动时留痕；逃生阀非默认态额外写审计事件。
                sandbox_audit::audit_sandbox_config_snapshot(
                    &handle,
                    mamba_manager::fs_block_enabled(),
                    mamba_manager::net_block_enabled(),
                );
                if let Err(e) = bun_manager::ensure_default_bun(&handle).await {
                    tracing::error!("[bun] 默认环境初始化失败：{e}");
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            mcp::sync_mcp_tools,
            mcp::call_mcp_tool,
            mcp_server::mcp_pairing_start,
            mcp_server::mcp_pairing_devices,
            mcp_server::mcp_pairing_revoke,
            mcp_server::mcp_pairing_rename,
            mcp_oauth::mcp_oauth_begin,
            mcp_oauth::mcp_oauth_wait,
            mcp_oauth::mcp_oauth_refresh,
            mamba_manager::init_mamba_env,
            mamba_manager::list_mamba_envs,
            mamba_manager::list_mamba_packages,
            mamba_manager::install_mamba_packages,
            mamba_manager::uninstall_mamba_packages,
            mamba_manager::reset_mamba_env,
            mamba_manager::delete_mamba_env,
            mamba_manager::run_python_script,
            script_cancel::cancel_script,
            script_cancel::list_active_script_runs,
            script_cancel::last_script_run_id,
            bun_manager::init_bun_env,
            bun_manager::list_bun_envs,
            bun_manager::list_bun_packages,
            bun_manager::install_bun_packages,
            bun_manager::uninstall_bun_packages,
            bun_manager::reset_bun_env,
            bun_manager::delete_bun_env,
            bun_manager::run_node_script,
            agent::commands::run_agent_task,
            agent::commands::run_task_ex,
            agent::commands::workbench_overview,
            agent::commands::get_status,
            agent::commands::wait_task,
            agent::commands::run_squad_task,
            agent::commands::cancel_squad_task,
            agent::commands::squad_watch_heartbeat,
            agent::commands::squad_member_approval_resolve,
            agent::commands::squad_pending_approvals,
            agent::commands::squad_watch_off,
            agent::commands::squad_set_unattended,
            agent::commands::squad_pause,
            agent::commands::squad_resume,
            agent::commands::squad_plan_approve,
            agent::commands::squad_inject_send,
            agent::commands::squad_checkpoint_resolve,
            agent::commands::squad_delivery_resolve,
            agent::commands::list_squad_tool_catalog,
            agent::commands::anchor_squad_memory,
            agent::commands::list_squad_memories,
            agent::commands::delete_squad_memory,
            agent::commands::get_squad_api_config,
            agent::commands::set_squad_api_config,
            agent::commands::submit_approval_decision,
            agent::commands::submit_choice_decision,
            agent::commands::submit_plan_decision,
            agent::commands::cancel_agent_task,
            agent::plugins::plugin_commands::extract_plugin_meta,
            agent::plugins::plugin_commands::test_user_plugin,
            net::http_probe,
            agent::commands::retry_subtask,
            agent::commands::skip_subtask,
            agent::commands::resolve_subtask,
            agent::commands::submit_run_guidance,
            agent::commands::begin_stage_attachment,
            agent::commands::append_stage_chunk,
            agent::commands::commit_stage_attachment,
            agent::commands::abort_stage_attachment,
            agent::commands::read_artifact,
            agent::commands::agent_export_run_package,
            agent::commands::agent_build_event_fork,
            agent::commands::branch_from_step,
            // T5-c 断点续跑：判定与执行两条命令（前端运行记录页 + MCP agent_resume 共用）。
            agent::commands::check_run_resume,
            agent::commands::resume_run,
            agent::commands::list_memories,
            agent::commands::get_memory_heatmap,
            agent::commands::anchor_memory,
            agent::commands::list_memory_candidates,
            agent::commands::confirm_memory_candidate,
            agent::commands::reject_memory_candidate,
            agent::commands::update_memory,
            agent::commands::delete_memory,
            agent::commands::recall_memory,
            agent::knowledge::wd_mem::wd_mem_read_project_memory,
            agent::knowledge::wd_mem::wd_mem_write_project_memory,
            // T3：工作空间快照的回退入口。此前只有 MCP 能调（mcp_server.rs 的
            // agent_snapshot_list / agent_snapshot_rollback），UI 侧一个命令都没注册，
            // 于是"运行前自动快照"抄了一份却没人能用。
            ws_snapshot::ws_snapshot_list,
            ws_snapshot::ws_snapshot_restore,
            // T3-b：逐块撤销与"把这个文件恢复到运行前"。整盘回退太粗（改坏 2 个写对 8 个
            // 时只有全留/全丢两个选项），这两个命令就是给那一屏补的粒度。
            agent::change::agent_change_revert,
            agent::change::agent_change_restore_file,
            fs_helper::canonicalize_path,
            fs_helper::migrate_storage_dir,
            logging::get_run_logs,
            logging::log_frontend,
            mcp_server::mcp_resolve_result,
            agent::knowledge::embedding::probe_embedding,
            agent::knowledge::memory::backfill_memory_vectors,
            agent::knowledge::vector_store::vector_status,
            agent::knowledge::vector_store::set_vector_path,
            agent::commands::kb_sync_asset,
            agent::commands::kb_remove_asset,
            agent::commands::kb_remove_kb_index,
            agent::commands::kb_rebuild_index,
            fs_scope_grant::record_fs_scope_grant,
            fs_scope_grant::restore_fs_scope,
            sandbox_audit::read_sandbox_audit_logs,
            agent::commands::sandbox_guard_status,
            host::commands::server_host_list,
            host::commands::server_host_get,
            host::commands::server_host_save,
            host::commands::server_host_delete,
            host::commands::server_host_test_connection,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
