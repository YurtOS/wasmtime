//! How much memory compiling a large module takes. A process of its own,
//! because it counts every allocation.

#![cfg(all(
    feature = "cranelift",
    feature = "parallel-compilation",
    feature = "wat"
))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use wasmtime::{Config, Engine, Result};

struct Counting;

/// How many functions the module has.
const FUNCTIONS: usize = 2_000;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
#[cfg_attr(miri, ignore)]
fn a_large_module() -> Result<()> {
    let mut wat = "(module (memory 1)".to_string();
    for i in 0..FUNCTIONS {
        write!(
            wat,
            "(func $f{i} (param i32) (result i32)
                (i32.store offset={i} (local.get 0) (i32.const {i}))
                (call $f{} (i32.load offset={i} (local.get 0)))
                (i32.add (call $f{} (local.get 0))))",
            i / 2,
            i / 3,
        )?;
    }
    wat.push(')');
    let wasm = wat::parse_str(&wat)?;
    drop(wat);

    let mut config = Config::new();
    config.parallel_compilation(false);
    let engine = Engine::new(&config)?;
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let compiled = engine.precompile_module(&wasm)?;
    let peak = PEAK.load(Relaxed) - before;
    let per_function = peak / FUNCTIONS;
    drop(compiled);
    // About 1800 on x86-64 and AArch64. Without the early drop in
    // `append_code`, without `compact`, or with larger inline buffers it is
    // over 2000.
    assert!(
        per_function < 1_950,
        "{per_function} bytes for each function"
    );
    Ok(())
}
