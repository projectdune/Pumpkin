use pumpkin_util::math::vector2::Vector2;
use std::{num::NonZero, sync::Arc};

use pumpkin_protocol::{
    bedrock::client::network_chunk_publisher_update::CNetworkChunkPublisherUpdate,
    java::client::play::CCenterChunk,
};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;

use crate::{
    entity::{EntityBase, player::Player},
    net::ClientPlatform,
};

/// Chunks a Java client goes on holding beyond its view, so that walking back and forth over a
/// chunk border doesn't send the same row of chunks every time.
const KEPT_BEYOND_VIEW: i32 = 4;
/// Centers a player left whose chunks stay loaded.
const LEFT_CENTERS: usize = 3;

/// How far from its center chunk, along either axis, a Java client holds chunks. It ignores any
/// further away than three beyond the distance the login names, which is the server's.
fn kept_distance(view_distance: NonZero<u8>, server_view_distance: NonZero<u8>) -> i32 {
    // `Cylindrical` reaches one chunk beyond the view distance.
    (i32::from(view_distance.get()) + 1 + KEPT_BEYOND_VIEW)
        .min(i32::from(server_view_distance.get()) + 3)
}

pub fn get_view_distance(player: &Player) -> NonZero<u8> {
    let fallback = NonZero::new(2).unwrap_or(NonZero::<u8>::MIN);
    let Some(server) = player.world().server.upgrade() else {
        return fallback;
    };
    let max_view_distance = match player.client.as_ref() {
        ClientPlatform::Java(_) => server.advanced_config.networking.java.view_distance,
        ClientPlatform::Bedrock(_) => server.advanced_config.networking.bedrock.view_distance,
    };
    player
        .config
        .load()
        .view_distance
        .clamp(fallback, max_view_distance)
}

// Checks if the target chunk is within Chebyshev distance (L_infinity) of the center chunk.
#[must_use]
#[inline]
pub fn is_within_chebyshev_distance(
    center: Vector2<i32>,
    target: Vector2<i32>,
    distance: i32,
) -> bool {
    (target.x - center.x).abs().max((target.y - center.y).abs()) <= distance
}

#[allow(clippy::too_many_lines)]
pub fn update_position(player: &Arc<Player>) {
    let entity = &player.get_entity();
    let new_chunk_center = entity.chunk_pos.load();
    let old_cylindrical = player.watched_section.load();

    let view_distance = get_view_distance(player);
    let new_cylindrical = Cylindrical::new(new_chunk_center, view_distance);

    // Vanilla `ChunkMap.move` -> re-pair on moves, not only on a view change.
    let world = player.world();
    world
        .entity_tracker
        .update_player_position(player, &world, old_cylindrical != new_cylindrical);

    // This does break when a new player spawns
    // if old_cylindrical.center == new_chunk_center {
    //     return;
    // }

    if old_cylindrical == new_cylindrical {
        return;
    }

    match player.client.as_ref() {
        ClientPlatform::Java(java_client) => {
            java_client.try_send_packet(&CCenterChunk {
                chunk_x: new_chunk_center.x.into(),
                chunk_z: new_chunk_center.y.into(),
            });
        }
        ClientPlatform::Bedrock(bedrock_client) => {
            if let Ok(data) = bedrock_client.serialize_packet(&CNetworkChunkPublisherUpdate::new(
                player.get_entity().block_pos.load(),
                u32::from(view_distance.get()) * 16,
            )) {
                bedrock_client.try_enqueue_packet(data);
            }
        }
    }
    let (loading_iter, unloading_iter) =
        Cylindrical::changed_chunks(old_cylindrical, new_cylindrical);
    let loading_chunks: Vec<_> = loading_iter.collect();
    let unloading_chunks: Vec<_> = unloading_iter.collect();

    let level = &world.level;
    let mut held_tickets = player
        .held_chunk_tickets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let is_spectator = player.is_spectator();
    let spectators_generate_chunks = world
        .level_info
        .load()
        .game_rules
        .spectators_generate_chunks;

    let new_view_level = (!is_spectator || spectators_generate_chunks).then(|| {
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_view_distance(
            u8::from(view_distance) + 1,
        )
    });

    let new_sim_level = (!is_spectator || spectators_generate_chunks).then(|| {
        let sim_dist = world.server.upgrade().map_or(10, |s| {
            s.advanced_config.networking.java.simulation_distance.get()
        });
        pumpkin_world::chunk_system::ChunkLoading::get_level_from_simulation_distance(sim_dist)
    });

    {
        let mut lock = level
            .chunk_loading
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(view) = new_view_level {
            lock.add_ticket(new_chunk_center, view);
        }
        if let Some(sim) = new_sim_level {
            lock.add_ticket(new_chunk_center, sim);
        }

        if let Some((held_center, held_view, held_sim)) =
            held_tickets.replace((new_chunk_center, new_view_level, new_sim_level))
        {
            if let Some(view) = held_view {
                let mut left = player
                    .left_chunk_tickets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if held_center == new_chunk_center {
                    lock.remove_ticket(held_center, view);
                } else {
                    left.push_back((held_center, view));
                }
                left.retain(|&(center, view)| {
                    let stays = center != new_chunk_center
                        && is_within_chebyshev_distance(new_chunk_center, center, KEPT_BEYOND_VIEW);
                    if !stays {
                        lock.remove_ticket(center, view);
                    }
                    stays
                });
                if left.len() > LEFT_CENTERS
                    && let Some((center, view)) = left.pop_front()
                {
                    lock.remove_ticket(center, view);
                }
            }
            if let Some(sim) = held_sim {
                lock.remove_ticket(held_center, sim);
            }
        }
        lock.send_change();
    };
    drop(held_tickets);

    let kept_distance = match player.client.as_ref() {
        ClientPlatform::Java(client) if !client.is_geyser() => {
            world.server.upgrade().map(|server| {
                kept_distance(
                    view_distance,
                    server.advanced_config.networking.java.view_distance,
                )
            })
        }
        // Bedrock clients drop chunks by a rule of their own.
        _ => None,
    };
    let stays = |pos: &Vector2<i32>| {
        kept_distance.is_some_and(|kept| is_within_chebyshev_distance(new_chunk_center, *pos, kept))
    };
    let mut back_in_view = Vec::new();
    {
        let mut sender = player
            .chunk_sender
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pos in &unloading_chunks {
            let kept = stays(pos)
                && level
                    .loaded_chunks
                    .get(pos)
                    .is_some_and(|chunk| sender.keep_chunk(*pos, chunk.value()));
            if !kept {
                sender.unload_chunk(&player.client, *pos);
            }
        }
        // Between the two: what changes in a chunk after it is kept, and before one can go out or
        // come back, is sent or makes the chunk count as changed.
        player.watched_section.store(new_cylindrical);
        for pos in &loading_chunks {
            let chunk = level.loaded_chunks.get(pos);
            if sender.take_back(*pos, chunk.as_deref()) {
                back_in_view.push(*pos);
            } else {
                sender.enqueue_chunk(*pos);
            }
        }
        sender.forget_kept_chunks(&player.client, stays);
    }
    player.pair_entities_in_chunks(&world, &back_in_view);

    // Make sure the watched section and the chunk watcher updates are async atomic. We want to
    // ensure what we unload when the player disconnects is correct.
    if !loading_chunks.is_empty() || !unloading_chunks.is_empty() {
        let level = world.level.clone();
        let world_clone = world.clone();
        let loading_chunks_clone = loading_chunks.clone();
        let unloading_chunks_clone = unloading_chunks;

        if let Some(server) = world.server.upgrade() {
            server.spawn_task(async move {
                level.mark_chunks_as_newly_watched(&loading_chunks_clone);
                let chunks_to_clean = level.mark_chunks_as_not_watched(&unloading_chunks_clone);

                if !chunks_to_clean.is_empty() {
                    world_clone
                        .remove_entities_in_chunks(&chunks_to_clean)
                        .await;
                    world_clone.level.clean_entity_chunks(&chunks_to_clean);
                }
            });
        }
    }

    if !loading_chunks.is_empty() {
        world.spawn_world_entity_chunks(player.clone(), loading_chunks);
    }
}
