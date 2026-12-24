use std::sync::{Arc, atomic::Ordering};

use pumpkin_core::server::Server;
use pumpkin_wasm_host_common::{
    plugin::PluginApiVersion,
    scheduler::{ScheduledTask, TaskScheduler},
};

use crate::runtime::guest_exports;
#[cfg(not(feature = "v0_2"))]
use crate::runtime::v0_2_disabled;

/// Runs the plugin tasks that are due on this tick.
pub fn tick(scheduler: &TaskScheduler, server: &Arc<Server>) {
    let current_tick = server.tick_count.load(Ordering::Relaxed) as u64;
    for task in scheduler.take_due_tasks(current_tick) {
        run_task(server, &task);
        scheduler.reschedule(task, current_tick);
    }
}

fn run_task(server: &Arc<Server>, task: &ScheduledTask) {
    let plugin = task.plugin.clone();
    let handler_id = task.handler_id;
    let server_clone = server.clone();
    let count_handles = pumpkin_core::server::tick_profile::enabled()
        && server
            .tick_count
            .load(Ordering::Relaxed)
            .unsigned_abs()
            .is_multiple_of(100);

    server.spawn_task(async move {
        let plugin_instance = plugin.plugin_instance.clone();
        let api_version = plugin.api_version;
        if let Err(error) = plugin
            .store
            .call_guest(move |mut guest| {
                Box::pin(async move {
                    match api_version {
                        PluginApiVersion::V0_1 => {
                            let instance =
                                guest_exports::<pumpkin_wasm_host_v0_1::Plugin>(&plugin_instance)?;
                            let (server_resource, server_rep) = guest.with(|mut store| {
                                let resource = store.data_mut().add(server_clone)?;
                                let rep = resource.rep();
                                Ok::<_, wasmtime::Error>((resource, rep))
                            })?;
                            let result = guest
                                .call(instance.func_handle_task(), (handler_id, server_resource))
                                .await;
                            guest.with(|mut store| {
                                let _ = store.data_mut().resource_table.delete::<Arc<Server>>(
                                    wasmtime::component::Resource::new_own(server_rep),
                                );
                                if count_handles {
                                    log_handles(&mut store.data_mut().resource_table);
                                }
                            });
                            result
                        }
                        #[cfg(feature = "v0_2")]
                        PluginApiVersion::V0_2 => {
                            let instance =
                                guest_exports::<pumpkin_wasm_host_v0_2::Plugin>(&plugin_instance)?;
                            let (server_resource, server_rep) = guest.with(|mut store| {
                                let resource = store.data_mut().add(server_clone)?;
                                let rep = resource.rep();
                                Ok::<_, wasmtime::Error>((resource, rep))
                            })?;
                            let result = guest
                                .call(instance.func_handle_task(), (handler_id, server_resource))
                                .await;
                            guest.with(|mut store| {
                                let _ = store.data_mut().resource_table.delete::<Arc<Server>>(
                                    wasmtime::component::Resource::new_own(server_rep),
                                );
                            });
                            result
                        }
                        #[cfg(not(feature = "v0_2"))]
                        PluginApiVersion::V0_2 => Err(v0_2_disabled()),
                    }
                })
            })
            .await
        {
            tracing::error!(handler_id, %error, "Wasm scheduled task failed");
        }
    });
}

/// Logs how many host handles the plugin holds, by type (as size and a type hash). wasmtime allows
/// 1,000,000 per plugin and every call fails once they are used up, so a number that only grows is
/// a leak that will stop the plugin, days later.
fn log_handles(table: &mut wasmtime::component::ResourceTable) {
    let mut types: Vec<(std::any::TypeId, usize, usize)> = Vec::new();
    let mut total = 0;
    for (_, entry) in table.iter_mut() {
        total += 1;
        let id = (*entry).type_id();
        match types.iter_mut().find(|t| t.0 == id) {
            Some(known) => known.2 += 1,
            None => types.push((id, std::mem::size_of_val(entry), 1)),
        }
    }
    types.sort_by_key(|t| std::cmp::Reverse(t.2));
    let types: Vec<String> = types
        .iter()
        .take(6)
        .map(|(id, size, count)| format!("{count}x{size}B/{id:?}"))
        .collect();
    tracing::info!("HANDLES total={total} {}", types.join(" "));
}
