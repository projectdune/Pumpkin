use super::*;
use crate::chunk::ChunkData;
use crate::chunk::format::LightContainer;
use crate::chunk_system::dag::Node;
use crate::chunk_system::dag::NodeKey;
use crate::chunk_system::schedule::{TaskHeapNode, Wanted};
use crate::generation::built_chunk::BuiltChunks;
use crate::generation::generator::{ChunkArea, CustomChunkGenerator, WorldGenerator};
use crate::generation::proto_chunk::ProtoChunk;
use crate::generation::proto_chunk_test::stage_parity::TestBlockRegistry;
use crate::level::Level;
use crate::world::WorldPortalExt;
use pumpkin_config::lighting::LightingEngineConfig;
use pumpkin_config::world::LevelConfig;
use pumpkin_data::dimension::Dimension;
use pumpkin_data::{Block, BlockStateId};
use slotmap::Key;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

#[test]
fn ensure_dependency_chain_builds_multistage_chain() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let wanted = Wanted::default();

    let chunk_pos = ChunkPos::new(0, 0);

    // Create a dependency node in the graph which will depend on the chain
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::None,
        ..Default::default()
    };

    // Build a chain up to Surface (Empty -> ... -> Surface)
    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &wanted,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface,
    );

    let start = (holder.current_stage as usize + 1).max(StagedChunkEnum::Empty as usize);
    let end = StagedChunkEnum::Surface as u8 as usize;

    // Ensure tasks were created, present in the DAG, and correctly chained
    for idx in start..=end {
        let key = holder.tasks[idx];
        assert!(!key.is_null(), "task {idx} was not created");

        let node = graph.nodes.get(key).expect("graph missing node");

        if idx == start {
            assert_eq!(node.in_degree, 0, "Start task should have 0 in_degree");
        } else {
            assert_eq!(
                node.in_degree, 1,
                "Intermediate task {idx} should have in_degree of 1"
            );
        }
    }

    // The dependency node should have its in_degree incremented
    let dep_node = graph.nodes.get(dependency_task).unwrap();
    assert_eq!(dep_node.in_degree, 1);

    // The entry task should have been queued
    let queued = queue.pop().expect("queue should have entry task");
    assert_eq!(queued.node_key(), holder.tasks[start]);
}

#[test]
fn ensure_dependency_chain_resumes_partial_chain() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let wanted = Wanted::default();

    let chunk_pos = ChunkPos::new(0, 0);
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Biomes,
        ..Default::default()
    };

    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &wanted,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface,
    );

    // Dynamically calculate the next stage after Biomes instead of guessing
    let empty = StagedChunkEnum::Empty as usize;
    let start = (holder.current_stage as usize + 1).max(empty);

    let queued = queue.pop().expect("queue should have entry task");
    assert_eq!(
        queued.node_key(),
        holder.tasks[start],
        "Should resume directly from the next stage after Biomes"
    );

    let entry_node = graph.nodes.get(queued.node_key()).unwrap();
    assert_eq!(
        entry_node.in_degree, 0,
        "Resumed task should have 0 in_degree because previous stages are already done"
    );
}

#[test]
fn ensure_dependency_chain_does_nothing_if_already_met() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let wanted = Wanted::default();

    let chunk_pos = ChunkPos::new(0, 0);
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Full,
        ..Default::default()
    };

    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &wanted,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface, // Requesting a lower stage than it currently is
    );

    // Ensure the function returned early without creating any tasks or queueing anything
    for task in &holder.tasks {
        assert!(
            task.is_null(),
            "No tasks should be created if the stage requirement is already met"
        );
    }
    assert!(queue.is_empty(), "Nothing should be queued");
}

#[test]
fn ensure_dependency_chain_respects_occupied_lock() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level: ChunkLevel = HashMapType::default();
    let wanted = Wanted::default();

    let chunk_pos = ChunkPos::new(0, 0);
    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(10, 10), StagedChunkEnum::Features));

    // Create an "occupy" node to simulate another thread/process currently working on this chunk
    let occupy_node = graph.nodes.insert(Node::new(
        ChunkPos::new(i32::MAX, i32::MAX),
        StagedChunkEnum::None,
    ));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::None,
        occupied: occupy_node,
        ..Default::default()
    };

    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &wanted,
        dependency_task,
        chunk_pos,
        &mut holder,
        StagedChunkEnum::Surface,
    );

    let start = StagedChunkEnum::Empty as usize;
    let entry_task = holder.tasks[start];

    let entry_node = graph.nodes.get(entry_task).unwrap();
    // The first task should depend on the occupy node finishing!
    assert_eq!(
        entry_node.in_degree, 1,
        "Entry task should be blocked by the occupy node"
    );

    // Therefore, the queue MUST be empty. It shouldn't fire until the occupy node drops.
    assert!(
        queue.is_empty(),
        "Task should not be queued because it is blocked by occupied status"
    );
}

#[test]
fn ensure_dependency_chain_early_return_skips_edge() {
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    let last_level = HashMapType::default();
    let wanted = Wanted::default();

    let dependency_task = graph
        .nodes
        .insert(Node::new(ChunkPos::new(1, 1), StagedChunkEnum::Surface));

    // Create a holder that is already at the required stage (Features > Surface)
    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Features,
        target_stage: StagedChunkEnum::Features,
        ..Default::default()
    };

    // Require 'Empty', but holder is already at 'Features'
    GenerationSchedule::ensure_dependency_chain(
        &mut graph,
        &mut queue,
        &last_level,
        &wanted,
        dependency_task,
        ChunkPos::new(0, 0),
        &mut holder,
        StagedChunkEnum::Empty,
    );

    let dep_node = graph.nodes.get(dependency_task).unwrap();

    // Because of the early return, the dependency_task should not have its in_degree increased
    assert_eq!(
        dep_node.in_degree, 0,
        "Dependency task should not be blocked if the neighbor is already past the required stage"
    );
}

#[test]
fn completed_proto_stage_drops_all_satisfied_tasks() {
    let mut graph = DAG::default();
    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::None,
        target_stage: StagedChunkEnum::StructureStart,
        ..Default::default()
    };

    for stage in StagedChunkEnum::Empty as usize..=StagedChunkEnum::StructureStart as usize {
        holder.tasks[stage] = graph.nodes.insert(Node::new(
            ChunkPos::new(0, 0),
            StagedChunkEnum::from(stage as u8),
        ));
    }

    for stage in StagedChunkEnum::Empty as usize..StagedChunkEnum::StructureStart as usize {
        graph.add_edge(holder.tasks[stage], holder.tasks[stage + 1]);
    }

    let returned_stage = StagedChunkEnum::Biomes as usize;
    for task_idx in
        (holder.current_stage as usize + 1)..=(returned_stage).min(holder.tasks.len() - 1)
    {
        if !holder.tasks[task_idx].is_null() {
            if let Some(old) = graph.nodes.remove(holder.tasks[task_idx]) {
                let mut edge = old.edge;
                while !edge.is_null() {
                    let cur = graph.edges.remove(edge).unwrap();
                    if let Some(node) = graph.nodes.get_mut(cur.to) {
                        node.in_degree -= 1;
                    }
                    edge = cur.next;
                }
            }
            holder.tasks[task_idx] = NodeKey::null();
        }
    }

    assert!(holder.tasks[StagedChunkEnum::Empty as usize].is_null());
    assert!(holder.tasks[StagedChunkEnum::Biomes as usize].is_null());
    assert!(!holder.tasks[StagedChunkEnum::StructureStart as usize].is_null());
    assert!(
        graph
            .nodes
            .get(holder.tasks[StagedChunkEnum::StructureStart as usize])
            .is_some()
    );
}

#[test]
fn cancellation_path_decrements_in_degree() {
    let mut graph = DAG::default();

    // Create a task that is waiting (in_degree = 1)
    let waiting_task_key = graph
        .nodes
        .insert(Node::new(ChunkPos::new(0, 0), StagedChunkEnum::Surface));
    let waiting_node = graph.nodes.get_mut(waiting_task_key).unwrap();
    waiting_node.in_degree = 1;

    // Create the occupy node that the task is waiting on
    let occupy_key = graph.nodes.insert(Node::new(
        ChunkPos::new(i32::MAX, i32::MAX),
        StagedChunkEnum::None,
    ));
    graph.add_edge(occupy_key, waiting_task_key);

    // Set up the chunk map to simulate an in-flight task
    let mut chunk_map = HashMapType::default();
    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Empty,
        target_stage: StagedChunkEnum::Surface,
        occupied: occupy_key,
        ..Default::default()
    };
    holder.tasks[StagedChunkEnum::Surface as usize] = waiting_task_key;
    chunk_map.insert(ChunkPos::new(0, 0), holder);

    // Simulate the cancellation logic from `work()`
    let mut nodes_to_drop = Vec::new();
    for holder in chunk_map.values_mut() {
        for task in &mut holder.tasks {
            if !task.is_null() {
                nodes_to_drop.push(*task);
                *task = NodeKey::null();
            }
        }
        if !holder.occupied.is_null() {
            nodes_to_drop.push(holder.occupied);
            holder.occupied = NodeKey::null();
        }
    }

    // Drop nodes using the proper graph edge traversal
    for node_key in nodes_to_drop {
        // Simulating the self.drop_node logic inside the test
        if let Some(old) = graph.nodes.remove(node_key) {
            let mut edge = old.edge;
            while !edge.is_null() {
                let cur = graph.edges.remove(edge).unwrap();
                if let Some(node) = graph.nodes.get_mut(cur.to) {
                    node.in_degree -= 1;
                }
                edge = cur.next;
            }
        }
    }

    // Assert that the waiting task was properly cleaned up
    assert!(
        graph.nodes.get(waiting_task_key).is_none(),
        "The waiting task should have been dropped during cancellation"
    );
}

#[test]
fn dag_drop_edge_chain_removes_all_edges() {
    let mut graph = DAG::default();
    let node1 = graph
        .nodes
        .insert(Node::new(ChunkPos::new(0, 0), StagedChunkEnum::Empty));
    let node2 = graph
        .nodes
        .insert(Node::new(ChunkPos::new(1, 0), StagedChunkEnum::Empty));

    let edge1 = graph.edges.insert(crate::chunk_system::dag::Edge::new(
        node1,
        crate::chunk_system::dag::EdgeKey::null(),
    ));
    let edge2 = graph
        .edges
        .insert(crate::chunk_system::dag::Edge::new(node2, edge1));

    assert_eq!(graph.edges.len(), 2);
    graph.drop_edge_chain(edge2);
    assert_eq!(graph.edges.len(), 0);
}

#[test]
fn dag_prune_edge_chain_removes_dead_target_edges() {
    let mut graph = DAG::default();
    let node_alive = graph
        .nodes
        .insert(Node::new(ChunkPos::new(0, 0), StagedChunkEnum::Empty));
    let node_dead = graph
        .nodes
        .insert(Node::new(ChunkPos::new(1, 0), StagedChunkEnum::Empty));

    let edge_alive = graph.edges.insert(crate::chunk_system::dag::Edge::new(
        node_alive,
        crate::chunk_system::dag::EdgeKey::null(),
    ));
    let edge_dead = graph
        .edges
        .insert(crate::chunk_system::dag::Edge::new(node_dead, edge_alive));

    // Remove node_dead from graph.nodes to simulate completed/dropped task
    graph.nodes.remove(node_dead);

    let mut head = edge_dead;
    let has_valid_task = graph.prune_edge_chain(&mut head);

    assert!(has_valid_task);
    assert_eq!(head, edge_alive);
    assert_eq!(graph.edges.len(), 1);
    assert!(graph.edges.contains_key(edge_alive));
    assert!(!graph.edges.contains_key(edge_dead));

    // Now remove node_alive as well
    graph.nodes.remove(node_alive);
    let has_valid_task = graph.prune_edge_chain(&mut head);
    assert!(!has_valid_task);
    assert!(head.is_null());
    assert_eq!(graph.edges.len(), 0);
}

#[test]
fn cancelled_out_of_range_task_clears_holder_task_slot() {
    let mut graph = DAG::default();
    let mut chunk_map = HashMapType::default();
    let pos = ChunkPos::new(0, 0);

    let stage = StagedChunkEnum::Biomes;
    let node_key = graph.nodes.insert(Node::new(pos, stage));

    let mut holder = ChunkHolder {
        current_stage: StagedChunkEnum::Empty,
        target_stage: StagedChunkEnum::None, // Chunk was downgraded / moved out of range
        dependency_stage: StagedChunkEnum::None,
        ..Default::default()
    };
    holder.tasks[stage as usize] = node_key;
    chunk_map.insert(pos, holder);

    // Simulate task processing loop cancellation when node.stage > effective_target
    let node = graph.nodes.get(node_key).unwrap().clone();
    let effective_target = chunk_map.get(&node.pos).map_or(StagedChunkEnum::None, |h| {
        h.target_stage.max(h.dependency_stage)
    });

    assert!(node.stage > effective_target);
    if let Some(holder) = chunk_map.get_mut(&node.pos) {
        let task_slot = &mut holder.tasks[node.stage as usize];
        if *task_slot == node_key {
            *task_slot = NodeKey::null();
        }
    }
    graph.fast_drop_node(node_key);

    let holder = chunk_map.get(&pos).unwrap();
    assert!(
        holder.tasks[stage as usize].is_null(),
        "Task slot must be null after cancellation"
    );
    assert!(
        holder.tasks.iter().all(Key::is_null),
        "All task slots must be null when idle"
    );
}

#[test]
fn features_task_waits_for_higher_priority_overlapping_features_neighbor() {
    let mut graph = DAG::default();
    let mut chunk_map = HashMapType::default();

    let earlier_pos = ChunkPos::new(-1, -1);
    let later_pos = ChunkPos::new(0, 0);

    let earlier_key = graph
        .nodes
        .insert(Node::new(earlier_pos, StagedChunkEnum::Features));
    let later_key = graph
        .nodes
        .insert(Node::new(later_pos, StagedChunkEnum::Features));

    let mut earlier_holder = ChunkHolder {
        current_stage: StagedChunkEnum::Carvers,
        target_stage: StagedChunkEnum::Full,
        ..Default::default()
    };
    earlier_holder.tasks[StagedChunkEnum::Features as usize] = earlier_key;
    chunk_map.insert(earlier_pos, earlier_holder);

    let mut later_holder = ChunkHolder {
        current_stage: StagedChunkEnum::Carvers,
        target_stage: StagedChunkEnum::Full,
        ..Default::default()
    };
    later_holder.tasks[StagedChunkEnum::Features as usize] = later_key;
    chunk_map.insert(later_pos, later_holder);

    assert!(GenerationSchedule::is_features_order_ready(
        &chunk_map,
        earlier_pos,
    ));
    assert!(!GenerationSchedule::is_features_order_ready(
        &chunk_map, later_pos,
    ));

    chunk_map.get_mut(&earlier_pos).unwrap().current_stage = StagedChunkEnum::Features;

    assert!(GenerationSchedule::is_features_order_ready(
        &chunk_map, later_pos,
    ));
}

/// Which of these tasks a world runs first: (chunk, its level, stage, seconds since it was asked for).
fn first_of(
    near_first: bool,
    tasks: &[(ChunkPos, i8, StagedChunkEnum, u32)],
) -> (ChunkPos, StagedChunkEnum) {
    let wanted = Wanted {
        near_first,
        ..Default::default()
    };
    let levels: ChunkLevel = tasks.iter().map(|t| (t.0, t.1)).collect();
    let mut graph = DAG::default();
    let mut queue = BinaryHeap::new();
    for &(pos, _, stage, age) in tasks {
        let mut node = Node::new(pos, stage);
        node.asked = 1000 - age;
        let priority = GenerationSchedule::calc_priority(&levels, &wanted, &node);
        queue.push(TaskHeapNode(priority, graph.nodes.insert(node)));
    }
    let node = &graph.nodes[queue.pop().unwrap().node_key()];
    (node.pos, node.stage)
}

#[test]
fn near_chunks_are_finished_first_only_where_the_order_does_not_matter() {
    let near = ChunkPos::new(20, 0);
    let far = ChunkPos::new(-20, 0);
    let tasks = [
        (far, 40, StagedChunkEnum::Biomes, 0),
        (near, 20, StagedChunkEnum::Biomes, 0),
        (near, 20, StagedChunkEnum::Lighting, 0),
    ];
    assert_eq!(first_of(true, &tasks), (near, StagedChunkEnum::Lighting));
    assert_eq!(first_of(false, &tasks), (far, StagedChunkEnum::Biomes));
}

#[test]
fn far_chunks_get_their_turn_while_players_keep_asking_for_near_ones() {
    let near = ChunkPos::new(20, 0);
    let far = ChunkPos::new(-20, 0);
    let after = |seconds| {
        first_of(
            true,
            &[
                (far, 42, StagedChunkEnum::Biomes, seconds),
                (near, 18, StagedChunkEnum::Biomes, 0),
            ],
        )
        .0
    };
    assert_eq!(after(5), near);
    assert_eq!(after(25), far);
}

/// An island that reaches over chunk borders, with lamps and roofs near them, as a plugin builds it:
/// every chunk on its own.
struct Island {
    order: Order,
    dimension: Dimension,
    /// How many chunks were made in one job.
    at_once: Arc<AtomicUsize>,
    shared: Option<Arc<Shared>>,
}

/// What worlds with the same generator have together, as a plugin's do.
#[derive(Default)]
struct Shared {
    built: BuiltChunks,
    /// How often a chunk was built.
    builds: AtomicUsize,
}

#[derive(Clone)]
struct Setup {
    order: Order,
    dimension: Dimension,
    lighting: LightingEngineConfig,
    shared: Option<Arc<Shared>>,
    /// Somebody changes the island as soon as its first chunk is there.
    changed: bool,
}

impl Setup {
    const fn new(order: Order, dimension: Dimension, lighting: LightingEngineConfig) -> Self {
        Self {
            order,
            dimension,
            lighting,
            shared: None,
            changed: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Order {
    ByStage,
    NearFirst,
    /// `NearFirst`, and the generator tells which chunks it builds in.
    NearFirstInArea,
    /// The generator is replaced all the time by one with another order.
    Changing,
}

const ISLAND: ChunkArea = ChunkArea {
    min: ChunkPos::new(-3, -3),
    max: ChunkPos::new(2, 2),
};

impl CustomChunkGenerator for Island {
    fn dimension(&self) -> &Dimension {
        &self.dimension
    }

    fn seed(&self) -> u64 {
        0
    }

    fn any_order(&self) -> bool {
        self.order != Order::ByStage
    }

    fn built_area(&self) -> Option<ChunkArea> {
        (self.order == Order::NearFirstInArea).then_some(ISLAND)
    }

    fn step_to_features(&self, cache: &mut Cache, _block_registry: &dyn WorldPortalExt) {
        if cache.size == 1 {
            self.at_once.fetch_add(1, Ordering::Relaxed);
        }
        let mid = ((cache.size * cache.size) >> 1) as usize;
        cache.chunks[mid].get_proto_chunk_mut().stage = StagedChunkEnum::Features;
    }

    fn step_to_noise(&self, chunk: &mut ProtoChunk) {
        match &self.shared {
            Some(shared)
                if (ISLAND.min.x..=ISLAND.max.x).contains(&chunk.x)
                    && (ISLAND.min.y..=ISLAND.max.y).contains(&chunk.z) =>
            {
                shared.built.place(0, chunk, |chunk| {
                    shared.builds.fetch_add(1, Ordering::Relaxed);
                    Self::build(chunk);
                });
            }
            _ => Self::build(chunk),
        }
        chunk.stage = StagedChunkEnum::Noise;
    }
}

impl Island {
    fn build(chunk: &mut ProtoChunk) {
        for x in chunk.x * 16..chunk.x * 16 + 16 {
            for z in chunk.z * 16..chunk.z * 16 + 16 {
                let edge = 40 + (x * 7 + z * 13).rem_euclid(5);
                if x * x + z * z > edge * edge {
                    continue;
                }
                for y in 50..60 {
                    chunk.set_block_state(x, y, z, Block::STONE.default_state);
                }
                // Tunnels open to the island's edge, a roof, and lamps on both sides of the borders.
                if z.rem_euclid(11) < 3 {
                    for y in 53..56 {
                        chunk.set_block_state(x, y, z, Block::AIR.default_state);
                    }
                }
                if x.rem_euclid(24) < 13 {
                    chunk.set_block_state(x, 66, z, Block::STONE.default_state);
                }
                if x.rem_euclid(15) == 0 && z.rem_euclid(11) == 1 {
                    chunk.set_block_state(x, 53, z, Block::GLOWSTONE.default_state);
                }
            }
        }
    }
}

type Light = Vec<Vec<u8>>;

#[derive(PartialEq)]
struct Seen {
    blocks: Vec<BlockStateId>,
    sky: Light,
    lamps: Light,
    /// Heightmaps, biomes and what is saved with the chunk.
    rest: String,
}

/// All chunks in view of players who come to these places, 150 ms apart, and how many chunks were
/// made in one job.
async fn island_seen_from(
    setup: Setup,
    players: &[ChunkPos],
) -> (BTreeMap<(i32, i32), Seen>, usize) {
    const VIEW: i32 = 8;
    let Setup {
        order, dimension, ..
    } = setup;
    let at_once = Arc::new(AtomicUsize::new(0));
    let folder = tempfile::TempDir::new().unwrap();
    let level = Level::from_root_folder(
        &LevelConfig {
            lighting: setup.lighting,
            ..Default::default()
        },
        folder.path().to_path_buf(),
        0,
        dimension.clone(),
    );
    level
        .world_portal
        .store(Arc::new(Some(Arc::new(TestBlockRegistry))));
    let set_order = |order| {
        level.set_world_gen(Arc::new(WorldGenerator::Custom(Arc::new(Island {
            order,
            dimension: dimension.clone(),
            at_once: at_once.clone(),
            shared: setup.shared.clone(),
        }))));
    };
    set_order(if order == Order::Changing {
        Order::NearFirstInArea
    } else {
        order
    });
    for &player in players {
        {
            let mut loading = level.chunk_loading.lock().unwrap();
            loading.add_ticket(
                player,
                ChunkLoading::get_level_from_view_distance(VIEW as u8),
            );
            loading.send_change();
        }
        if order == Order::Changing {
            for i in 0..75 {
                set_order([Order::NearFirst, Order::NearFirstInArea, Order::ByStage][i % 3]);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        } else {
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    // Every player can see chunks up to -6..=6, which is three more than the island has.
    let wanted: Vec<_> = (-6..=6)
        .flat_map(|x| (-6..=6).map(move |z| ChunkPos::new(x, z)))
        .collect();
    let started = Instant::now();
    let mut changed = !setup.changed;
    while !wanted
        .iter()
        .all(|pos| level.loaded_chunks.contains_key(pos))
        || !changed
    {
        if !changed && let Some(chunk) = level.loaded_chunks.get(&ChunkPos::new(0, 0)) {
            let lamp = Block::GLOWSTONE.default_state.id;
            for x in 0..16 {
                chunk.section.set_block_absolute_y(x, 55, 0, lamp);
            }
            changed = true;
        }
        assert!(started.elapsed() < Duration::from_secs(60));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let bytes = |sections: &[LightContainer]| -> Light {
        sections
            .iter()
            .map(|section| {
                (0..4096)
                    .map(|i| section.get(i & 15, i >> 8, (i >> 4) & 15))
                    .collect()
            })
            .collect()
    };
    let seen = wanted
        .iter()
        .map(|pos| {
            let chunk = level.loaded_chunks.get(pos).unwrap().clone();
            let light = chunk.light_engine.lock().unwrap();
            let seen = Seen {
                blocks: chunk.section.dump_blocks(),
                sky: bytes(&light.sky_light),
                lamps: bytes(&light.block_light),
                rest: format!(
                    "{:?} {:?} {:?} {:?}",
                    *chunk.heightmap.lock().unwrap(),
                    chunk.section.dump_biomes(),
                    chunk.status,
                    chunk.light_populated,
                ),
            };
            ((pos.x, pos.y), seen)
        })
        .collect();
    level.shutdown().await;
    (seen, at_once.load(Ordering::Relaxed))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_island_is_the_same_whatever_order_its_chunks_are_made_in() {
    the_same_whatever_order(Dimension::THE_END).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_island_without_a_sky_is_the_same_whatever_order_its_chunks_are_made_in() {
    the_same_whatever_order(Dimension::THE_NETHER).await;
}

fn assert_same(
    expected: &BTreeMap<(i32, i32), Seen>,
    seen: &BTreeMap<(i32, i32), Seen>,
    case: &str,
) {
    for (pos, expected) in expected {
        let seen = &seen[pos];
        assert!(expected.blocks == seen.blocks, "blocks of {pos:?} {case}");
        assert!(expected.sky == seen.sky, "sky light of {pos:?} {case}");
        assert!(expected.lamps == seen.lamps, "lamps of {pos:?} {case}");
        assert_eq!(expected.rest, seen.rest, "of {pos:?} {case}");
    }
}

async fn the_same_whatever_order(dimension: Dimension) {
    use LightingEngineConfig::{Dark, Default, Full};
    for lighting in [Default, Full, Dark] {
        let setup = |order| Setup::new(order, dimension.clone(), lighting);
        let (expected, at_once) =
            island_seen_from(setup(Order::ByStage), &[ChunkPos::new(0, 0)]).await;
        assert_eq!(at_once, 0);
        if lighting == Default {
            let lit = |light: &Light| light.iter().flatten().any(|&level| level > 0 && level < 15);
            assert!(expected.values().any(|seen| lit(&seen.sky)));
            assert!(expected.values().any(|seen| lit(&seen.lamps)));
        }

        let (east, north) = (ChunkPos::new(2, 0), ChunkPos::new(0, -2));
        for players in [
            &[ChunkPos::new(0, 0)][..],
            &[east, north],
            &[north, ChunkPos::new(-2, 1), east],
        ] {
            for order in [Order::NearFirst, Order::NearFirstInArea, Order::Changing] {
                let (seen, at_once) = island_seen_from(setup(order), players).await;
                let light = lighting as u8;
                assert_same(
                    &expected,
                    &seen,
                    &format!("from {players:?}, {order:?}, light {light}"),
                );
                // With light to work out, all in view but the island and the chunks next to it.
                let alone = expected
                    .keys()
                    .filter(|(x, z)| lighting != Default || !ISLAND.is_near(ChunkPos::new(*x, *z)));
                match order {
                    Order::NearFirstInArea => {
                        assert!(at_once >= alone.count(), "{at_once} in one job");
                    }
                    Order::Changing => {}
                    Order::ByStage | Order::NearFirst => assert_eq!(at_once, 0),
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_in_one_world_does_not_show_in_the_next_with_the_same_generator() {
    for lighting in [LightingEngineConfig::Default, LightingEngineConfig::Full] {
        let player = &[ChunkPos::new(0, 0)];
        let setup = Setup::new(Order::NearFirstInArea, Dimension::OVERWORLD, lighting);
        let (expected, _) = island_seen_from(setup.clone(), player).await;
        let shared = Some(Arc::<Shared>::default());
        let (first, _) = island_seen_from(
            Setup {
                shared: shared.clone(),
                changed: true,
                ..setup.clone()
            },
            player,
        )
        .await;
        assert!(first[&(0, 0)].blocks != expected[&(0, 0)].blocks);
        let (second, _) = island_seen_from(Setup { shared, ..setup }, player).await;
        assert_same(&expected, &second, "in the second world");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn worlds_that_open_at_the_same_moment_have_their_island_built_once() {
    const PLAYER: &[ChunkPos] = &[ChunkPos::new(0, 0)];
    let setup = Setup::new(
        Order::NearFirstInArea,
        Dimension::OVERWORLD,
        LightingEngineConfig::Full,
    );
    let (expected, _) = island_seen_from(setup.clone(), PLAYER).await;
    let shared = Arc::<Shared>::default();
    let setup = Setup {
        shared: Some(shared.clone()),
        ..setup
    };
    let worlds: Vec<_> = (0..8)
        .map(|_| tokio::spawn(island_seen_from(setup.clone(), PLAYER)))
        .collect();
    for world in worlds {
        assert_same(&expected, &world.await.unwrap().0, "in one of 8 worlds");
    }
    let chunks = (ISLAND.max.x - ISLAND.min.x + 1) * (ISLAND.max.y - ISLAND.min.y + 1);
    assert_eq!(shared.builds.load(Ordering::Relaxed), chunks as usize);
}

#[test]
fn only_chunks_with_nothing_in_or_next_to_them_are_made_at_once() {
    let far = ChunkPos::new(10, 0);
    let around = || (-1..=1).flat_map(|x| (-1..=1).map(move |z| far.add_raw(x, z)));
    let holder = || ChunkHolder {
        target_stage: StagedChunkEnum::Full,
        current_stage: StagedChunkEnum::Empty,
        fresh: true,
        ..Default::default()
    };
    let mut chunks: HashMapType<_, _> = around().map(|pos| (pos, holder())).collect();
    let empty = |chunks: &HashMapType<_, _>, area, target| {
        let light = LightingEngineConfig::Default;
        GenerationSchedule::stands_alone_up_to(chunks, area, light, far, target)
    };
    let full = StagedChunkEnum::Full;

    assert_eq!(empty(&chunks, Some(ISLAND), full), Some(true));
    assert_eq!(empty(&chunks, None, full), Some(false));
    let next_to_it = ChunkArea {
        max: ChunkPos::new(9, 0),
        ..ISLAND
    };
    assert_eq!(empty(&chunks, Some(next_to_it), full), Some(false));
    let same_light = |chunks: &HashMapType<_, _>, area| {
        let light = LightingEngineConfig::Full;
        GenerationSchedule::stands_alone_up_to(chunks, area, light, far, full)
    };
    assert_eq!(same_light(&chunks, Some(next_to_it)), Some(true));
    assert_eq!(same_light(&chunks, None), Some(false));

    // A chunk next to it isn't read from disk yet: only its light has to wait for that.
    let neighbor = far.add_raw(1, 1);
    chunks.get_mut(&neighbor).unwrap().current_stage = StagedChunkEnum::None;
    assert_eq!(empty(&chunks, Some(ISLAND), full), None);
    assert_eq!(
        empty(&chunks, Some(ISLAND), StagedChunkEnum::Carvers),
        Some(true)
    );
    // It is finished: a player may have built there since.
    let finished = ChunkData::empty_sync(neighbor.x, neighbor.y);
    let holder = chunks.get_mut(&neighbor).unwrap();
    holder.current_stage = full;
    assert_eq!(empty(&chunks, Some(ISLAND), full), None);
    chunks.get_mut(&neighbor).unwrap().chunk = Some(Chunk::Level(finished.clone()));
    assert_eq!(empty(&chunks, Some(ISLAND), full), Some(true));
    let lamp = Block::GLOWSTONE.default_state.id;
    finished.section.set_block_absolute_y(0, 64, 0, lamp);
    assert_eq!(empty(&chunks, Some(ISLAND), full), Some(false));
    // It was saved before, so it can hold anything.
    let saved = chunks.get_mut(&neighbor).unwrap();
    (saved.current_stage, saved.fresh) = (full, false);
    assert_eq!(empty(&chunks, Some(ISLAND), full), Some(false));
    chunks.remove(&neighbor);
    assert_eq!(empty(&chunks, Some(ISLAND), full), Some(false));
}
