use std::time::Duration;

use wasmtime::{Enabled, InstanceAllocationStrategy, PoolingAllocationConfig};

/// The most a pooled slot keeps resident between calls, of what they dirtied. Calls that dirty less cost no page faults;
/// ones that read a few dozen rows dirty between one and two megabytes of memory.
const RESIDENT_MEMORY: usize = 4 << 20;
const RESIDENT_TABLE: usize = 1 << 20;
const RESIDENT_STACK: usize = 128 << 10;

/// Engine-wide settings and the limits every instance runs under.
#[derive(Clone, Debug)]
pub struct Config {
    /// Largest linear memory an instance may have, in bytes.
    pub max_memory: usize,
    /// Largest message in either direction, in bytes: the call's function
    /// name or arguments, a host reply, a request or the guest's output.
    /// Bounds what one call retains outside linear memory.
    pub max_message_bytes: usize,
    /// Most tables a module may define.
    pub max_tables: u32,
    /// Most elements any one table may hold.
    pub max_table_elements: usize,
    /// Native stack wasm frames may use, in bytes.
    pub max_wasm_stack: usize,
    /// Size of each call's fiber stack, in bytes. Host futures are polled on
    /// it too, so it must leave room above `max_wasm_stack`.
    pub async_stack_size: usize,
    /// How often the engine's epoch advances. Deadlines are checked, and busy
    /// guests yield to the executor, once per tick.
    pub epoch_tick: Duration,
    /// The most calls that run at once, when the caller enforces that; one
    /// past it fails to instantiate. Calls then reuse a pool's memory and
    /// stacks, where the kernel can report which pages a call dirtied.
    /// Otherwise, and when `None`, each call maps its own.
    pub instances: Option<u32>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            max_memory: 64 << 20,
            max_message_bytes: 16 << 20,
            max_tables: 4,
            max_table_elements: 65_536,
            max_wasm_stack: 512 << 10,
            async_stack_size: 2 << 20,
            epoch_tick: Duration::from_millis(10),
            instances: None,
        }
    }
}

impl Config {
    pub(crate) fn engine(&self) -> wasmtime::Config {
        let mut config = wasmtime::Config::new();
        config.epoch_interruption(true).max_wasm_stack(self.max_wasm_stack).async_stack_size(self.async_stack_size);
        // Without the page scan, resetting a slot copies or unmaps far more than the call dirtied, which costs more
        // than fresh mappings.
        if let Some(instances) = self.instances
            && PoolingAllocationConfig::is_pagemap_scan_available()
        {
            config
                .async_stack_zeroing(true)
                .allocation_strategy(InstanceAllocationStrategy::Pooling(self.pool(instances)));
        }
        config
    }

    fn pool(&self, instances: u32) -> PoolingAllocationConfig {
        let mut pool = PoolingAllocationConfig::new();
        pool.total_core_instances(instances)
            .total_memories(instances)
            .total_stacks(instances)
            .total_tables(instances.saturating_mul(self.max_tables))
            .max_tables_per_module(self.max_tables)
            .table_elements(self.max_table_elements)
            .max_memory_size(self.max_memory)
            // Instance metadata is allocated per call, so this only has to exceed what any accepted module needs.
            .max_core_instance_size(64 << 20)
            // Reuse the slots already resident before touching another.
            .max_unused_warm_slots(0)
            .linear_memory_keep_resident(RESIDENT_MEMORY)
            .table_keep_resident(RESIDENT_TABLE)
            .async_stack_keep_resident(RESIDENT_STACK)
            .pagemap_scan(Enabled::Yes);
        pool
    }
}
