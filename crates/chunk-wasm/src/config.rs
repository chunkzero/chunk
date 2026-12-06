use std::time::Duration;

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
    /// Preallocates instance slots instead of mapping memory per call.
    pub pooling: Option<Pooling>,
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
            pooling: None,
        }
    }
}

/// Pooling allocator sizing. Each slot reserves one instance, its memory,
/// its tables and one fiber stack.
#[derive(Clone, Copy, Debug)]
pub struct Pooling {
    /// Most calls that may hold an instance at once. A call beyond it fails
    /// with [`CallError::Instantiate`](crate::CallError::Instantiate).
    pub max_instances: u32,
}

impl Config {
    pub(crate) fn engine(&self) -> wasmtime::Config {
        let mut config = wasmtime::Config::new();
        config.epoch_interruption(true).max_wasm_stack(self.max_wasm_stack).async_stack_size(self.async_stack_size);
        if let Some(pooling) = self.pooling {
            let n = pooling.max_instances;
            let mut pool = wasmtime::PoolingAllocationConfig::default();
            pool.total_core_instances(n)
                .total_memories(n)
                .total_tables(n.saturating_mul(self.max_tables))
                .total_stacks(n)
                .max_memories_per_module(1)
                .max_tables_per_module(self.max_tables)
                .max_memory_size(self.max_memory)
                .table_elements(self.max_table_elements);
            config.allocation_strategy(wasmtime::InstanceAllocationStrategy::Pooling(pool));
        }
        config
    }
}
