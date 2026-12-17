//! Load an arbitrary wasm module conforming to spec/ABI.md and drive it
//! through the `Reference` trait. Uses wasmtime so a `run_frame()` that
//! infinite-loops traps cleanly via the per-call fuel budget (or epoch
//! interruption when running in fast non-fuel mode, falling back to fuel
//! mode on timeout for determinism).
//!
//! ## CompiledWasm sharing
//!
//! Cranelift compilation of a wasm module is expensive; `CompiledWasm`
//! compiles the module and wires all import stubs once, and every parallel
//! testcase worker instantiates from that shared `CompiledWasm`.

use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use wasmtime::{
    Engine, Instance, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder, TypedFunc,
};

use lockstep::palette::index_to_rgba;
use lockstep::{Reference, NES_PIXELS};

const MAX_ROM: usize = 8 * 1024 * 1024;
/// Hard per-load fuel cap (5B fuel) preventing unbounded pre-emulation inside `emu_load_rom`.
/// All fuel actually spent in instantiation, `emu_init`, and `emu_load_rom` is also accounted into `total_fuel()`.
const MAX_LOAD_ROM_FUEL: u64 = 5_000_000_000;
/// Hard per-instance linear-memory cap (256 MiB) preventing `memory.grow` OOM DoS.
const MAX_LINEAR_MEMORY_BYTES: usize = 256 * 1024 * 1024;
/// Hard per-instance table element cap.
const MAX_TABLE_ELEMENTS: usize = 10_000;
/// Hard per-frame audio drain cap (~5.5x normal 735 samples/frame at 44.1 kHz)
/// preventing a malicious `emu_audio_samples()` from allocating gigabytes on the host.
const MAX_AUDIO_SAMPLES_PER_FRAME: usize = 4096;
/// Required audio sample rate per `spec/ABI.md`.
const REQUIRED_AUDIO_RATE_HZ: u32 = 44_100;

/// Per-frame deadline in epoch ticks (each tick = 100 ms → 5 seconds) when
/// running without instruction-level fuel metering. If hit, the grader re-runs
/// that testcase in exact fuel-metered mode so traps remain deterministic.
const EPOCH_DEADLINE_FRAME: u64 = 50;
const EPOCH_DEADLINE_LOAD_ROM: u64 = 300;

/// Pre-compiled wasm module + import linker shared across all parallel workers.
pub struct CompiledWasm {
    engine: Engine,
    module: Module,
    linker: Linker<StoreLimits>,
    consume_fuel: bool,
}

impl CompiledWasm {
    /// Compile `wasm_bytes` once with deterministic NaN canonicalization and
    /// deterministic relaxed SIMD.
    ///
    /// - `consume_fuel = true`: exact deterministic fuel metering per call.
    /// - `consume_fuel = false`: no per-block fuel counter overhead; uses
    ///   `epoch_interruption` as a hang guard (caller must advance `engine()`
    ///   periodically and fall back to fuel mode if `epoch_trapped()` is set).
    pub fn compile(wasm_bytes: &[u8], consume_fuel: bool) -> Result<Arc<Self>> {
        let mut config = wasmtime::Config::new();
        config.consume_fuel(consume_fuel);
        config.epoch_interruption(!consume_fuel);
        config.cranelift_nan_canonicalization(true);
        config.relaxed_simd_deterministic(true);
        let engine = Engine::new(&config)?;

        let module = Module::new(&engine, wasm_bytes)
            .context("compiling candidate wasm — invalid module?")?;

        let mut linker = Linker::new(&engine);
        for import in module.imports() {
            let module_name = import.module();
            let field_name = import.name();

            match import.ty() {
                wasmtime::ExternType::Func(fty) => {
                    if field_name == "emscripten_notify_memory_growth" {
                        linker.func_wrap(module_name, field_name, |_: i32| {})?;
                        continue;
                    }

                    // Per spec/ABI.md ("No threads, no filesystem, no clock, no main loop.
                    // Every import traps when called"), trap all host/WASI imports including
                    // `wasi_snapshot_preview1::random_get`, `clock_time_get`, etc.
                    let trap_msg = format!(
                        "candidate called forbidden import: {module_name}::{field_name}"
                    );
                    linker.func_new(
                        module_name,
                        field_name,
                        fty.clone(),
                        move |_caller, _params, _results| Err(anyhow!("{trap_msg}").into()),
                    )?;
                }
                wasmtime::ExternType::Memory(_)
                | wasmtime::ExternType::Table(_)
                | wasmtime::ExternType::Global(_) => {
                    bail!(
                        "candidate imports a non-function: {module_name}::{field_name}. \
                         The ABI requires the module to own its memory \
                         (no -s IMPORTED_MEMORY)."
                    );
                }
            }
        }

        Ok(Arc::new(Self {
            engine,
            module,
            linker,
            consume_fuel,
        }))
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }
}

pub struct WasmCandidate {
    label: String,
    store: Store<StoreLimits>,
    memory: Memory,
    consume_fuel: bool,

    rom_buf_ptr: u32,
    fb_ptr: u32,
    f_load_rom: TypedFunc<i32, i32>,
    f_set_keys: TypedFunc<i32, ()>,
    f_run_frame: TypedFunc<(), ()>,
    f_framebuffer: TypedFunc<(), i32>,
    f_audio_buffer: TypedFunc<(), i32>,
    f_audio_samples: TypedFunc<(), i32>,
    cached_audio_rate: u32,
    cached_boot_frames: u32,

    idx_local: Box<[u16; NES_PIXELS]>,
    fb_local: Box<[u32; NES_PIXELS]>,

    fuel_per_frame: u64,
    fuel_load_rom: u64,

    init_fuel: u64,
    load_rom_fuel: u64,
    run_frame_fuel: u64,
    run_frame_calls: u64,
    boot_frames_remaining: u32,
    epoch_trapped: bool,
    last_frame_trapped: bool,
    idx_dirty: bool,
}

impl WasmCandidate {
    /// Fuel used by `emu_run_frame` (and per-frame auxiliary exports) since the last `load_rom`.
    pub fn run_frame_fuel(&self) -> u64 {
        self.run_frame_fuel
    }

    /// Fuel used by instantiation, `_initialize`, `emu_init`, and pre-load ABI calls.
    pub fn init_fuel(&self) -> u64 {
        self.init_fuel
    }

    /// Fuel used by `emu_load_rom` (and post-load `emu_framebuffer`) on the last `load_rom`.
    pub fn load_rom_fuel(&self) -> u64 {
        self.load_rom_fuel
    }

    /// Total metered fuel (`run_frame_fuel + load_rom_fuel + init_fuel`) so computation shifted
    /// into instantiation, `emu_init`, or `emu_load_rom` is amortized into CPU efficiency scoring.
    pub fn total_fuel(&self) -> u64 {
        self.run_frame_fuel
            .saturating_add(self.load_rom_fuel)
            .saturating_add(self.init_fuel)
    }

    /// Scored `emu_run_frame` calls since the last `load_rom` (excludes `emu_boot_frames`).
    pub fn run_frame_calls(&self) -> u64 {
        self.run_frame_calls
    }

    /// Current size of the module's linear memory in bytes. Memory only
    /// grows, so read after a run this is the peak.
    pub fn memory_bytes(&self) -> u64 {
        self.memory.data_size(&self.store) as u64
    }

    /// True if any call in non-fuel mode hit an epoch timeout (caller should
    /// re-run this testcase in deterministic fuel-metered mode).
    pub fn epoch_trapped(&self) -> bool {
        self.epoch_trapped
    }

    /// Run a per-frame auxiliary guest export (`emu_set_keys`, `emu_audio_samples`,
    /// `emu_audio_buffer`) under the same fuel/epoch budget and bill its fuel into
    /// `self.run_frame_fuel` so candidates cannot dodge CPU metering by moving
    /// emulation work out of `emu_run_frame()`.
    fn call_per_frame_metered<T, F>(&mut self, call: F) -> Result<T>
    where
        F: FnOnce(&mut Store<StoreLimits>) -> Result<T>,
    {
        if self.consume_fuel {
            self.store.set_fuel(self.fuel_per_frame)?;
        } else {
            self.store.set_epoch_deadline(EPOCH_DEADLINE_FRAME);
        }
        match call(&mut self.store) {
            Ok(v) => {
                if self.consume_fuel {
                    let left = self.store.get_fuel().unwrap_or(0);
                    self.run_frame_fuel += self.fuel_per_frame.saturating_sub(left);
                }
                Ok(v)
            }
            Err(e) => {
                if self.consume_fuel {
                    self.run_frame_fuel += self.fuel_per_frame;
                } else if e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::Interrupt) {
                    self.epoch_trapped = true;
                }
                self.last_frame_trapped = true;
                Err(e)
            }
        }
    }

    /// Drain audio samples without copying them into a host Vec.
    pub fn discard_audio(&mut self) -> Result<()> {
        let f = self.f_audio_samples.clone();
        self.call_per_frame_metered(|store| f.call(store, ()).context("draining audio"))?;
        Ok(())
    }

    /// Convenience constructor compiling `wasm_bytes` with fuel metering enabled
    /// (used by `oracle` and single-use callers).
    pub fn new(
        wasm_bytes: &[u8],
        label: String,
        fuel_per_frame: u64,
        fuel_load_rom: u64,
    ) -> Result<Self> {
        let compiled = CompiledWasm::compile(wasm_bytes, true)?;
        Self::from_compiled(&compiled, label, fuel_per_frame, fuel_load_rom)
    }

    /// Fast instantiation from a pre-compiled `CompiledWasm`.
    pub fn from_compiled(
        compiled: &CompiledWasm,
        label: String,
        fuel_per_frame: u64,
        fuel_load_rom: u64,
    ) -> Result<Self> {
        if fuel_per_frame == 0 {
            bail!("grader config: fuel_per_frame must be > 0 (got 0 — typo in grader.yaml?)");
        }
        if fuel_load_rom == 0 {
            bail!("grader config: fuel_load_rom must be > 0 (got 0 — typo in grader.yaml?)");
        }

        let fuel_load_rom = fuel_load_rom.min(MAX_LOAD_ROM_FUEL);
        let consume_fuel = compiled.consume_fuel;
        let limits = StoreLimitsBuilder::new()
            .memory_size(MAX_LINEAR_MEMORY_BYTES)
            .table_elements(MAX_TABLE_ELEMENTS)
            .build();
        let mut store = Store::new(&compiled.engine, limits);
        store.limiter(|s| s);
        let mut init_fuel = 0u64;
        if consume_fuel {
            store.set_fuel(fuel_per_frame).context("initial fuel")?;
        } else {
            store.set_epoch_deadline(EPOCH_DEADLINE_FRAME);
        }

        let instance = compiled
            .linker
            .instantiate(&mut store, &compiled.module)
            .context("instantiating — likely a start-function trap")?;
        if consume_fuel {
            let left = store.get_fuel().unwrap_or(0);
            init_fuel = init_fuel.saturating_add(fuel_per_frame.saturating_sub(left));
        }

        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or_else(|| anyhow!("candidate has no exported `memory`"))?;

        if let Ok(init_rt) = instance.get_typed_func::<(), ()>(&mut store, "_initialize") {
            if consume_fuel {
                store.set_fuel(fuel_per_frame)?;
            } else {
                store.set_epoch_deadline(EPOCH_DEADLINE_FRAME);
            }
            init_rt.call(&mut store, ()).context("_initialize trapped")?;
            if consume_fuel {
                let left = store.get_fuel().unwrap_or(0);
                init_fuel = init_fuel.saturating_add(fuel_per_frame.saturating_sub(left));
            }
        }

        let f_init = get_typed::<(), i32>(&instance, &mut store, "emu_init")?;
        let f_rom_buffer = get_typed::<(), i32>(&instance, &mut store, "emu_rom_buffer")?;
        let f_load_rom = get_typed::<i32, i32>(&instance, &mut store, "emu_load_rom")?;
        let f_set_keys = get_typed::<i32, ()>(&instance, &mut store, "emu_set_keys")?;
        let f_run_frame = get_typed::<(), ()>(&instance, &mut store, "emu_run_frame")?;
        let f_framebuffer = get_typed::<(), i32>(&instance, &mut store, "emu_framebuffer")?;

        let _f_reset = get_typed::<(), i32>(&instance, &mut store, "emu_reset")?;

        let f_audio_buffer = get_typed::<(), i32>(&instance, &mut store, "emu_audio_buffer")?;
        let f_audio_samples = get_typed::<(), i32>(&instance, &mut store, "emu_audio_samples")?;
        let f_audio_rate = get_typed::<(), i32>(&instance, &mut store, "emu_audio_rate")?;
        let f_boot_frames = instance.get_typed_func::<(), i32>(&mut store, "emu_boot_frames").ok();

        if consume_fuel {
            store.set_fuel(fuel_load_rom)?;
        } else {
            store.set_epoch_deadline(EPOCH_DEADLINE_LOAD_ROM);
        }
        let ok = f_init.call(&mut store, ()).context("emu_init trapped")?;
        if ok == 0 {
            bail!("emu_init returned 0 (failure)");
        }

        let rom_buf_ptr = f_rom_buffer.call(&mut store, ()).context("emu_rom_buffer trapped")? as u32;
        let cached_audio_rate = f_audio_rate
            .call(&mut store, ())
            .context("emu_audio_rate trapped")? as u32;
        if cached_audio_rate != REQUIRED_AUDIO_RATE_HZ {
            bail!(
                "emu_audio_rate() returned {cached_audio_rate} Hz; ABI requires {REQUIRED_AUDIO_RATE_HZ} Hz"
            );
        }
        let cached_boot_frames = match &f_boot_frames {
            Some(f) => f.call(&mut store, ()).unwrap_or(0).clamp(0, 120) as u32,
            None => 0,
        };

        // Call `emu_framebuffer()` opportunistically before `emu_load_rom()`, but
        // do NOT fail instantiation if a candidate lazily allocates its console
        // inside `emu_load_rom()` (strict pointer & bounds validation happens
        // immediately after `emu_load_rom()` succeeds).
        let fb_ptr = f_framebuffer.call(&mut store, ()).map(|p| p as u32).unwrap_or(0);
        if consume_fuel {
            let left = store.get_fuel().unwrap_or(0);
            init_fuel = init_fuel.saturating_add(fuel_load_rom.saturating_sub(left));
        }

        Ok(Self {
            label,
            store,
            memory,
            consume_fuel,
            rom_buf_ptr,
            fb_ptr,
            f_load_rom,
            f_set_keys,
            f_run_frame,
            f_framebuffer,
            f_audio_buffer,
            f_audio_samples,
            cached_audio_rate,
            cached_boot_frames,
            idx_local: Box::new([0u16; NES_PIXELS]),
            fb_local: Box::new([0u32; NES_PIXELS]),
            fuel_per_frame,
            fuel_load_rom,
            init_fuel,
            load_rom_fuel: 0,
            run_frame_fuel: 0,
            run_frame_calls: 0,
            boot_frames_remaining: 0,
            epoch_trapped: false,
            last_frame_trapped: false,
            idx_dirty: false,
        })
    }

    pub fn load_rom(&mut self, rom: &[u8]) -> Result<()> {
        if rom.len() > MAX_ROM {
            bail!("ROM too large: {} > {MAX_ROM}", rom.len());
        }

        if self.rom_buf_ptr < 16 {
            bail!(
                "emu_rom_buffer() returned invalid/dangling pointer {:#x} (e.g. unallocated Vec::new().as_mut_ptr() == 0x1); allocate a backing buffer first",
                self.rom_buf_ptr
            );
        }

        let mem_size = self.memory.data_size(&self.store);
        let Some(rom_buf_end) = (self.rom_buf_ptr as usize).checked_add(MAX_ROM) else {
            bail!("emu_rom_buffer() overflow for required {MAX_ROM}-byte staging buffer");
        };
        if rom_buf_end > mem_size {
            bail!(
                "emu_rom_buffer() = {:#x} but memory is {mem_size} bytes; \
                 ABI requires a full {MAX_ROM}-byte ROM staging buffer (ends at {rom_buf_end:#x})",
                self.rom_buf_ptr,
            );
        }

        self.memory
            .write(&mut self.store, self.rom_buf_ptr as usize, rom)
            .context("writing ROM into wasm memory")?;

        self.epoch_trapped = false;
        if self.consume_fuel {
            self.store.set_fuel(self.fuel_load_rom)?;
        } else {
            self.store.set_epoch_deadline(EPOCH_DEADLINE_LOAD_ROM);
        }
        let ok = match self.f_load_rom.call(&mut self.store, rom.len() as i32) {
            Ok(v) => v,
            Err(e) => {
                if !self.consume_fuel
                    && e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::Interrupt)
                {
                    self.epoch_trapped = true;
                }
                return Err(e).context("emu_load_rom trapped");
            }
        };
        if ok == 0 {
            bail!("emu_load_rom returned 0 (failure)");
        }
        let mut load_fuel = 0u64;
        if self.consume_fuel {
            let left = self.store.get_fuel().unwrap_or(0);
            load_fuel = load_fuel.saturating_add(self.fuel_load_rom.saturating_sub(left));
        }

        if self.consume_fuel {
            self.store.set_fuel(self.fuel_per_frame)?;
        } else {
            self.store.set_epoch_deadline(EPOCH_DEADLINE_FRAME);
        }
        let new_fb = self
            .f_framebuffer
            .call(&mut self.store, ())
            .context("emu_framebuffer trapped after load_rom")? as u32;
        if self.consume_fuel {
            let left = self.store.get_fuel().unwrap_or(0);
            load_fuel = load_fuel.saturating_add(self.fuel_per_frame.saturating_sub(left));
        }
        let mem_size_after = self.memory.data_size(&self.store);
        let Some(fb_end) = (new_fb as usize).checked_add(NES_PIXELS * 2) else {
            bail!("emu_framebuffer() = {new_fb:#x} overflows address space");
        };
        if fb_end > mem_size_after {
            bail!(
                "emu_framebuffer() = {new_fb:#x} but memory is only {mem_size_after} bytes \
                 (framebuffer would end at {fb_end:#x})"
            );
        }
        // v2.5 disjointness guard: framebuffer must not overlap the full 8 MiB ROM staging buffer.
        let rom_lo = self.rom_buf_ptr as usize;
        let rom_hi = rom_lo.saturating_add(MAX_ROM);
        let fb_lo = new_fb as usize;
        if fb_lo < rom_hi && rom_lo < fb_end {
            bail!(
                "emu_framebuffer() [{fb_lo:#x}..{fb_end:#x}) overlaps 8 MiB ROM buffer [{rom_lo:#x}..{rom_hi:#x})"
            );
        }
        self.fb_ptr = new_fb;
        self.load_rom_fuel = load_fuel;
        self.run_frame_fuel = 0;
        self.run_frame_calls = 0;
        self.boot_frames_remaining = self.cached_boot_frames;
        self.epoch_trapped = false;
        self.last_frame_trapped = false;
        self.idx_dirty = false;

        Ok(())
    }

    fn step_guest_frame(&mut self) -> bool {
        if self.consume_fuel {
            if self.store.set_fuel(self.fuel_per_frame).is_err() {
                self.last_frame_trapped = true;
                return false;
            }
        } else {
            self.store.set_epoch_deadline(EPOCH_DEADLINE_FRAME);
        }

        let result = self.f_run_frame.call(&mut self.store, ());
        // Do not count `emu_boot_frames` in `run_frame_calls` (prevents fuel/frame denominator
        // dilution via cheap no-op boot frames) while still billing their fuel into `run_frame_fuel`.
        if self.boot_frames_remaining > 0 {
            self.boot_frames_remaining -= 1;
        } else {
            self.run_frame_calls += 1;
        }
        if let Err(e) = result {
            // Bill the full per-frame budget on any trap so a candidate that
            // immediately executes `unreachable` cannot earn cpu_score = 1.0.
            if self.consume_fuel {
                self.run_frame_fuel += self.fuel_per_frame;
            } else if e.downcast_ref::<wasmtime::Trap>() == Some(&wasmtime::Trap::Interrupt) {
                self.epoch_trapped = true;
            }
            self.last_frame_trapped = true;
            if self.label == "reference" {
                eprintln!("oracle: reference runtime trapped (backtrace redacted)");
            } else {
                eprintln!("[{}] run_frame trap: {e}", self.label);
            }
            return false;
        }
        if self.consume_fuel {
            let left = self.store.get_fuel().unwrap_or(0);
            self.run_frame_fuel += self.fuel_per_frame.saturating_sub(left);
        }
        self.last_frame_trapped = false;
        true
    }

    fn copy_indices_from_guest(&mut self, expand_rgba: bool) {
        let mem = self.memory.data(&self.store);
        let start = self.fb_ptr as usize;
        let Some(end) = start.checked_add(NES_PIXELS * 2) else {
            eprintln!("[{}] framebuffer pointer overflow", self.label);
            return;
        };
        if end > mem.len() {
            eprintln!("[{}] framebuffer out of bounds after growth", self.label);
            return;
        }
        let src = &mem[start..end];
        if expand_rgba {
            for (i, px) in src.chunks_exact(2).enumerate() {
                let idx = u16::from_le_bytes([px[0], px[1]]) & 0x1FF;
                self.idx_local[i] = idx;
                self.fb_local[i] = index_to_rgba(idx);
            }
        } else {
            #[cfg(target_endian = "little")]
            {
                // SAFETY: `idx_local` is aligned `[u16; NES_PIXELS]` and `src` is `NES_PIXELS * 2` bytes.
                let dst_bytes = unsafe {
                    std::slice::from_raw_parts_mut(
                        self.idx_local.as_mut_ptr().cast::<u8>(),
                        NES_PIXELS * 2,
                    )
                };
                dst_bytes.copy_from_slice(src);
                for v in self.idx_local.iter_mut() {
                    *v &= 0x1FF;
                }
            }
            #[cfg(not(target_endian = "little"))]
            for (i, px) in src.chunks_exact(2).enumerate() {
                self.idx_local[i] = u16::from_le_bytes([px[0], px[1]]) & 0x1FF;
            }
        }
        self.idx_dirty = false;
    }
}

impl Reference for WasmCandidate {
    fn name(&self) -> &str {
        &self.label
    }

    fn run_frame(&mut self) {
        if self.step_guest_frame() {
            self.copy_indices_from_guest(true);
        }
    }

    fn run_frame_index_only(&mut self) {
        if self.step_guest_frame() {
            self.copy_indices_from_guest(false);
        }
    }

    fn run_frame_step_only(&mut self) {
        if self.step_guest_frame() {
            self.idx_dirty = true;
        }
    }

    fn framebuffer_matches_indices(&self, expected: &[u16; NES_PIXELS]) -> bool {
        if self.last_frame_trapped {
            return false;
        }
        if !self.idx_dirty {
            return &*self.idx_local == expected;
        }
        #[cfg(target_endian = "little")]
        {
            let mem = self.memory.data(&self.store);
            let start = self.fb_ptr as usize;
            let Some(end) = start.checked_add(NES_PIXELS * 2) else {
                return false;
            };
            if end > mem.len() {
                return false;
            }
            // SAFETY: `expected` is `[u16; NES_PIXELS]` (no padding, LE).
            let exp_bytes = unsafe {
                std::slice::from_raw_parts(expected.as_ptr().cast::<u8>(), NES_PIXELS * 2)
            };
            &mem[start..end] == exp_bytes
        }
        #[cfg(not(target_endian = "little"))]
        {
            false
        }
    }

    fn last_frame_trapped(&self) -> bool {
        self.last_frame_trapped
    }

    fn materialize_indices(&mut self) {
        if self.idx_dirty && !self.last_frame_trapped {
            self.copy_indices_from_guest(false);
        }
    }

    fn set_keys(&mut self, keys: u16) {
        let f = self.f_set_keys.clone();
        let _ = self.call_per_frame_metered(|store| Ok(f.call(store, keys as i32)?));
    }

    fn framebuffer(&self) -> &[u32; NES_PIXELS] {
        &self.fb_local
    }

    fn index_framebuffer(&self) -> &[u16; NES_PIXELS] {
        &self.idx_local
    }

    fn drain_audio(&mut self) -> Vec<i16> {
        let mut out = Vec::new();
        self.drain_audio_into(&mut out);
        out
    }

    fn drain_audio_into(&mut self, out: &mut Vec<i16>) {
        out.clear();
        let f_samples = self.f_audio_samples.clone();
        let samples = match self.call_per_frame_metered(|store| Ok(f_samples.call(store, ())?)) {
            Ok(n) if n > 0 => (n as usize).min(MAX_AUDIO_SAMPLES_PER_FRAME),
            _ => return,
        };
        let f_buf = self.f_audio_buffer.clone();
        let ptr = match self.call_per_frame_metered(|store| Ok(f_buf.call(store, ())?)) {
            Ok(p) => p as u32 as usize,
            _ => return,
        };
        let Some(byte_count) = samples.checked_mul(2) else {
            return;
        };
        let Some(end) = ptr.checked_add(byte_count) else {
            return;
        };
        let mem = self.memory.data(&self.store);
        if end > mem.len() {
            return;
        }
        // Disjointness guard: audio buffer [ptr..end) must be strictly disjoint from
        // both the full 8 MiB ROM staging buffer and the 256×240×2 framebuffer.
        // Fail closed on overflow via checked_add (no saturating_add wrap window).
        let rom_lo = self.rom_buf_ptr as usize;
        let Some(rom_hi) = rom_lo.checked_add(MAX_ROM) else {
            return;
        };
        if ptr < rom_hi && rom_lo < end {
            return;
        }
        let fb_lo = self.fb_ptr as usize;
        let Some(fb_hi) = fb_lo.checked_add(NES_PIXELS * 2) else {
            return;
        };
        if ptr < fb_hi && fb_lo < end {
            return;
        }
        let src = &mem[ptr..end];
        #[cfg(target_endian = "little")]
        {
            out.resize(samples, 0);
            // SAFETY: `out` has `samples * 2` writable bytes and target is little-endian.
            let dst = unsafe {
                std::slice::from_raw_parts_mut(out.as_mut_ptr().cast::<u8>(), byte_count)
            };
            dst.copy_from_slice(src);
        }
        #[cfg(not(target_endian = "little"))]
        {
            out.reserve(samples);
            for c in src.chunks_exact(2) {
                out.push(i16::from_le_bytes([c[0], c[1]]));
            }
        }
    }

    fn discard_pending_audio(&mut self) {
        let f = self.f_audio_samples.clone();
        let _ = self.call_per_frame_metered(|store| Ok(f.call(store, ())?));
    }

    fn audio_rate(&self) -> u32 {
        self.cached_audio_rate
    }

    fn boot_frames(&self) -> u32 {
        self.cached_boot_frames
    }
}

fn get_typed<P, R>(
    instance: &Instance,
    store: &mut Store<StoreLimits>,
    name: &str,
) -> Result<TypedFunc<P, R>>
where
    P: wasmtime::WasmParams,
    R: wasmtime::WasmResults,
{
    instance
        .get_typed_func(store, name)
        .with_context(|| format!("missing or wrong-signature export: `{name}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_u32_leb(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_i32_leb(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let b = (v & 0x7F) as u8;
            v >>= 7;
            let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
            out.push(if done { b } else { b | 0x80 });
            if done {
                break;
            }
        }
    }

    fn section(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut s = vec![id];
        push_u32_leb(&mut s, payload.len() as u32);
        s.extend_from_slice(payload);
        s
    }

    fn body_i32(val: i32) -> Vec<u8> {
        let mut b = vec![0x00, 0x41]; // 0 locals, i32.const
        push_i32_leb(&mut b, val);
        b.push(0x0B); // end
        b
    }

    /// Minimal zero-dependency binary WASM module builder for ABI security tests.
    fn build_test_wasm(
        audio_rate: i32,
        audio_samples: i32,
        audio_ptr: i32,
        run_frame_ops: &[u8],
        lazy_fb_trap_before_load: bool,
    ) -> Vec<u8> {
        // Types: 0: ()->i32, 1: (i32)->i32, 2: (i32)->(), 3: ()->()
        let types = [
            4u8,
            0x60, 0, 1, 0x7F,
            0x60, 1, 0x7F, 1, 0x7F,
            0x60, 1, 0x7F, 0,
            0x60, 0, 0,
        ];
        // Functions (10): init(0), rom_buf(0), load_rom(1), reset(0), set_keys(2),
        // run_frame(3), fb(0), aud_buf(0), aud_samples(0), aud_rate(0)
        let funcs = [10u8, 0, 0, 1, 0, 2, 3, 0, 0, 0, 0];
        // Memory: min 160 pages (10 MiB)
        let mut mem = vec![1u8, 0x00];
        push_u32_leb(&mut mem, 160);
        // Global 0: (mut i32) = 0 ($loaded)
        let globals = [1u8, 0x7F, 0x01, 0x41, 0x00, 0x0B];
        // Exports: memory + 10 functions
        let exp_names = [
            ("memory", 0x02u8, 0u32),
            ("emu_init", 0x00, 0),
            ("emu_rom_buffer", 0x00, 1),
            ("emu_load_rom", 0x00, 2),
            ("emu_reset", 0x00, 3),
            ("emu_set_keys", 0x00, 4),
            ("emu_run_frame", 0x00, 5),
            ("emu_framebuffer", 0x00, 6),
            ("emu_audio_buffer", 0x00, 7),
            ("emu_audio_samples", 0x00, 8),
            ("emu_audio_rate", 0x00, 9),
        ];
        let mut exps = Vec::new();
        push_u32_leb(&mut exps, exp_names.len() as u32);
        for (name, kind, idx) in exp_names {
            push_u32_leb(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(kind);
            push_u32_leb(&mut exps, idx);
        }
        // Bodies
        let load_body = vec![0x00, 0x41, 0x01, 0x24, 0x00, 0x41, 0x01, 0x0B]; // global.set 0 = 1; return 1
        let set_keys_body = vec![0x00, 0x0B];
        let mut run_body = vec![0x00];
        run_body.extend_from_slice(run_frame_ops);
        run_body.push(0x0B);
        let fb_body = if lazy_fb_trap_before_load {
            // if (global.get 0 == 0) { unreachable } else { 8519680 }
            let mut b = vec![0x00, 0x23, 0x00, 0x45, 0x04, 0x7F, 0x00, 0x05, 0x41];
            push_i32_leb(&mut b, 8_519_680);
            b.extend_from_slice(&[0x0B, 0x0B]);
            b
        } else {
            body_i32(8_519_680)
        };
        let bodies = [
            body_i32(1),
            body_i32(65_536),
            load_body,
            body_i32(1),
            set_keys_body,
            run_body,
            fb_body,
            body_i32(audio_ptr),
            body_i32(audio_samples),
            body_i32(audio_rate),
        ];
        let mut code = Vec::new();
        push_u32_leb(&mut code, bodies.len() as u32);
        for b in bodies {
            push_u32_leb(&mut code, b.len() as u32);
            code.extend_from_slice(&b);
        }

        let mut wasm = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
        wasm.extend(section(1, &types));
        wasm.extend(section(3, &funcs));
        wasm.extend(section(5, &mem));
        wasm.extend(section(6, &globals));
        wasm.extend(section(7, &exps));
        wasm.extend(section(10, &code));
        wasm
    }

    #[test]
    fn negative_audio_buffer_ptr_does_not_panic_host() {
        let wasm = build_test_wasm(44_100, 735, -1, &[], false);
        let mut c = WasmCandidate::new(&wasm, "neg-ptr".into(), 50_000_000, 50_000_000).unwrap();
        c.load_rom(&[0u8; 64]).unwrap();
        let samples = c.drain_audio();
        assert!(samples.is_empty(), "negative audio pointer must be safely ignored without panic");
    }

    #[test]
    fn huge_audio_samples_is_capped_without_oom() {
        let wasm = build_test_wasm(44_100, 100_000_000, 8_704_000, &[], false);
        let mut c = WasmCandidate::new(&wasm, "huge-aud".into(), 50_000_000, 50_000_000).unwrap();
        c.load_rom(&[0u8; 64]).unwrap();
        let samples = c.drain_audio();
        assert_eq!(samples.len(), MAX_AUDIO_SAMPLES_PER_FRAME);
    }

    #[test]
    fn audio_buffer_disjointness_from_rom_and_framebuffer_enforced() {
        // build_test_wasm layout (160 pages = 10_485_760 B):
        //   ROM buffer : [65_536 .. 8_454_144)   (8 MiB)
        //   Framebuffer: [8_519_680 .. 8_642_560) (256*240*2 B)
        for (label, ptr, samples) in [
            ("rom_start", 65_536i32, 735i32),
            ("rom_tail_overlap", 65_536 + (MAX_ROM as i32) - 4, 16),
            ("fb_start", 8_519_680, 735),
            ("fb_leading_overlap", 8_519_680 - 4, 16),
            ("fb_tail_overlap", 8_519_680 + (NES_PIXELS as i32 * 2) - 2, 16),
            ("oom_tail", 10_485_760 - 16, 16),
        ] {
            let wasm = build_test_wasm(44_100, samples, ptr, &[], false);
            let mut c = WasmCandidate::new(&wasm, label.into(), 50_000_000, 50_000_000).unwrap();
            c.load_rom(&[0u8; 64]).unwrap();
            let got = c.drain_audio();
            assert!(
                got.is_empty(),
                "{label}: overlapping/OOB audio buffer ptr={ptr} samples={samples} must be rejected, got {} samples",
                got.len()
            );
        }

        // Adjacent right after framebuffer end & strictly in-bounds MUST succeed
        for (label, ptr, samples) in [
            ("just_after_fb", 8_519_680 + (NES_PIXELS as i32 * 2), 735i32),
            ("disjoint_high", 8_704_000, 735),
            ("between_rom_and_fb", 65_536 + (MAX_ROM as i32), 735),
        ] {
            let wasm = build_test_wasm(44_100, samples, ptr, &[], false);
            let mut c = WasmCandidate::new(&wasm, label.into(), 50_000_000, 50_000_000).unwrap();
            c.load_rom(&[0u8; 64]).unwrap();
            let got = c.drain_audio();
            assert_eq!(got.len(), samples as usize, "{label}: disjoint audio buffer should succeed");
        }
    }

    #[test]
    fn memory_grow_oom_is_blocked_by_store_limits() {
        // i32.const 65535; memory.grow 0; drop
        let mut ops = vec![0x41];
        push_i32_leb(&mut ops, 65_535);
        ops.extend_from_slice(&[0x40, 0x00, 0x1A]);
        let wasm = build_test_wasm(44_100, 0, 65_536, &ops, false);
        let mut c = WasmCandidate::new(&wasm, "oom".into(), 50_000_000, 50_000_000).unwrap();
        c.load_rom(&[0u8; 64]).unwrap();
        c.run_frame();
        assert!(
            (c.memory_bytes() as usize) <= MAX_LINEAR_MEMORY_BYTES,
            "memory_bytes {} exceeded StoreLimits cap",
            c.memory_bytes()
        );
    }

    #[test]
    fn lazy_preload_framebuffer_succeeds_after_load_rom() {
        let wasm = build_test_wasm(44_100, 0, 65_536, &[], true);
        let mut c = WasmCandidate::new(&wasm, "lazy-fb".into(), 50_000_000, 50_000_000).unwrap();
        c.load_rom(&[0u8; 64]).unwrap();
        c.run_frame();
        assert!(!c.last_frame_trapped());
    }

    #[test]
    fn wrong_audio_rate_is_rejected() {
        let wasm = build_test_wasm(22_050, 0, 65_536, &[], false);
        let res = WasmCandidate::new(&wasm, "bad-rate".into(), 50_000_000, 50_000_000);
        assert!(res.is_err(), "non-44100 Hz emu_audio_rate must be rejected");
    }

    #[test]
    fn trap_in_run_frame_marks_trapped_and_bills_full_fuel() {
        // opcode 0x00 = unreachable
        let wasm = build_test_wasm(44_100, 0, 65_536, &[0x00], false);
        let mut c = WasmCandidate::new(&wasm, "trap".into(), 123_456, 50_000_000).unwrap();
        c.load_rom(&[0u8; 64]).unwrap();
        c.run_frame();
        assert!(c.last_frame_trapped());
        assert_eq!(c.run_frame_fuel(), 123_456);
        let zeros = [0u16; NES_PIXELS];
        assert!(!c.framebuffer_matches_indices(&zeros), "trapped frame must never match indices");
    }

    #[test]
    fn rom_buffer_smaller_than_8mib_is_rejected() {
        // Build a minimal WASM with only 40 pages (2.5 MiB) of linear memory.
        let types = [
            4u8,
            0x60, 0, 1, 0x7F,
            0x60, 1, 0x7F, 1, 0x7F,
            0x60, 1, 0x7F, 0,
            0x60, 0, 0,
        ];
        let funcs = [10u8, 0, 0, 1, 0, 2, 3, 0, 0, 0, 0];
        let mut mem = vec![1u8, 0x00];
        push_u32_leb(&mut mem, 40);
        let exp_names = [
            ("memory", 0x02u8, 0u32),
            ("emu_init", 0x00, 0),
            ("emu_rom_buffer", 0x00, 1),
            ("emu_load_rom", 0x00, 2),
            ("emu_reset", 0x00, 3),
            ("emu_set_keys", 0x00, 4),
            ("emu_run_frame", 0x00, 5),
            ("emu_framebuffer", 0x00, 6),
            ("emu_audio_buffer", 0x00, 7),
            ("emu_audio_samples", 0x00, 8),
            ("emu_audio_rate", 0x00, 9),
        ];
        let mut exps = Vec::new();
        push_u32_leb(&mut exps, exp_names.len() as u32);
        for (name, kind, idx) in exp_names {
            push_u32_leb(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(kind);
            push_u32_leb(&mut exps, idx);
        }
        let bodies = [
            body_i32(1),
            body_i32(65_536),
            body_i32(1),
            body_i32(1),
            vec![0x00, 0x0B],
            vec![0x00, 0x0B],
            body_i32(1_048_576),
            body_i32(65_536),
            body_i32(0),
            body_i32(44_100),
        ];
        let mut code = Vec::new();
        push_u32_leb(&mut code, bodies.len() as u32);
        for b in bodies {
            push_u32_leb(&mut code, b.len() as u32);
            code.extend_from_slice(&b);
        }
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
        wasm.extend(section(1, &types));
        wasm.extend(section(3, &funcs));
        wasm.extend(section(5, &mem));
        wasm.extend(section(7, &exps));
        wasm.extend(section(10, &code));

        let mut c = WasmCandidate::new(&wasm, "tiny-rom-buf".into(), 50_000_000, 50_000_000).unwrap();
        let err = c.load_rom(&[0u8; 64]).expect_err("ROM buffer < 8 MiB must be rejected");
        assert!(
            format!("{err:#}").contains("8388608"),
            "expected 8 MiB error message, got: {err:#}"
        );
    }

    #[test]
    fn boot_frames_do_not_dilute_run_frame_calls_and_load_rom_fuel_is_tracked() {
        // Export optional emu_boot_frames() -> 10 alongside the 10 mandatory exports.
        let types = [
            4u8,
            0x60, 0, 1, 0x7F,
            0x60, 1, 0x7F, 1, 0x7F,
            0x60, 1, 0x7F, 0,
            0x60, 0, 0,
        ];
        let funcs = [11u8, 0, 0, 1, 0, 2, 3, 0, 0, 0, 0, 0];
        let mut mem = vec![1u8, 0x00];
        push_u32_leb(&mut mem, 160);
        let exp_names = [
            ("memory", 0x02u8, 0u32),
            ("emu_init", 0x00, 0),
            ("emu_rom_buffer", 0x00, 1),
            ("emu_load_rom", 0x00, 2),
            ("emu_reset", 0x00, 3),
            ("emu_set_keys", 0x00, 4),
            ("emu_run_frame", 0x00, 5),
            ("emu_framebuffer", 0x00, 6),
            ("emu_audio_buffer", 0x00, 7),
            ("emu_audio_samples", 0x00, 8),
            ("emu_audio_rate", 0x00, 9),
            ("emu_boot_frames", 0x00, 10),
        ];
        let mut exps = Vec::new();
        push_u32_leb(&mut exps, exp_names.len() as u32);
        for (name, kind, idx) in exp_names {
            push_u32_leb(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(kind);
            push_u32_leb(&mut exps, idx);
        }
        let bodies = [
            body_i32(1),
            body_i32(65_536),
            body_i32(1),
            body_i32(1),
            vec![0x00, 0x0B],
            vec![0x00, 0x0B],
            body_i32(8_519_680),
            body_i32(65_536),
            body_i32(0),
            body_i32(44_100),
            body_i32(10),
        ];
        let mut code = Vec::new();
        push_u32_leb(&mut code, bodies.len() as u32);
        for b in bodies {
            push_u32_leb(&mut code, b.len() as u32);
            code.extend_from_slice(&b);
        }
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
        wasm.extend(section(1, &types));
        wasm.extend(section(3, &funcs));
        wasm.extend(section(5, &mem));
        wasm.extend(section(7, &exps));
        wasm.extend(section(10, &code));

        let mut c = WasmCandidate::new(&wasm, "boot-dilute".into(), 50_000_000, 50_000_000).unwrap();
        assert_eq!(c.boot_frames(), 10);
        c.load_rom(&[0u8; 64]).unwrap();
        assert!(c.load_rom_fuel() > 0, "load_rom fuel must be metered");
        for _ in 0..10 {
            c.run_frame_index_only();
        }
        assert_eq!(c.run_frame_calls(), 0, "boot frames must not inflate run_frame_calls");
        for _ in 0..5 {
            c.run_frame_index_only();
        }
        assert_eq!(c.run_frame_calls(), 5, "only scored frames count toward run_frame_calls");
        assert!(c.init_fuel() > 0, "emu_init/pre-load fuel must be metered");
        assert_eq!(c.total_fuel(), c.run_frame_fuel() + c.load_rom_fuel() + c.init_fuel());
    }

    #[test]
    fn wasi_random_get_import_traps() {
        // Types: 0: ()->i32, 1: (i32)->i32, 2: (i32)->(), 3: ()->(), 4: (i32,i32)->i32
        let types = [
            5u8,
            0x60, 0, 1, 0x7F,
            0x60, 1, 0x7F, 1, 0x7F,
            0x60, 1, 0x7F, 0,
            0x60, 0, 0,
            0x60, 2, 0x7F, 0x7F, 1, 0x7F,
        ];
        // Import func 0: wasi_snapshot_preview1::random_get (type 4)
        let mut imps = vec![1u8];
        let m = b"wasi_snapshot_preview1";
        let n = b"random_get";
        push_u32_leb(&mut imps, m.len() as u32);
        imps.extend_from_slice(m);
        push_u32_leb(&mut imps, n.len() as u32);
        imps.extend_from_slice(n);
        imps.push(0x00); // func
        push_u32_leb(&mut imps, 4);

        // Defined funcs 1..10
        let funcs = [10u8, 0, 0, 1, 0, 2, 3, 0, 0, 0, 0];
        let mut mem = vec![1u8, 0x00];
        push_u32_leb(&mut mem, 160);
        let exp_names = [
            ("memory", 0x02u8, 0u32),
            ("emu_init", 0x00, 1),
            ("emu_rom_buffer", 0x00, 2),
            ("emu_load_rom", 0x00, 3),
            ("emu_reset", 0x00, 4),
            ("emu_set_keys", 0x00, 5),
            ("emu_run_frame", 0x00, 6),
            ("emu_framebuffer", 0x00, 7),
            ("emu_audio_buffer", 0x00, 8),
            ("emu_audio_samples", 0x00, 9),
            ("emu_audio_rate", 0x00, 10),
        ];
        let mut exps = Vec::new();
        push_u32_leb(&mut exps, exp_names.len() as u32);
        for (name, kind, idx) in exp_names {
            push_u32_leb(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(kind);
            push_u32_leb(&mut exps, idx);
        }
        // emu_run_frame calls random_get(65536, 16); drop
        let mut run_body = vec![0x00, 0x41];
        push_i32_leb(&mut run_body, 65_536);
        run_body.push(0x41);
        push_i32_leb(&mut run_body, 16);
        run_body.extend_from_slice(&[0x10, 0x00, 0x1A, 0x0B]);
        let bodies = [
            body_i32(1),
            body_i32(65_536),
            body_i32(1),
            body_i32(1),
            vec![0x00, 0x0B],
            run_body,
            body_i32(8_519_680),
            body_i32(65_536),
            body_i32(0),
            body_i32(44_100),
        ];
        let mut code = Vec::new();
        push_u32_leb(&mut code, bodies.len() as u32);
        for b in bodies {
            push_u32_leb(&mut code, b.len() as u32);
            code.extend_from_slice(&b);
        }
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
        wasm.extend(section(1, &types));
        wasm.extend(section(2, &imps));
        wasm.extend(section(3, &funcs));
        wasm.extend(section(5, &mem));
        wasm.extend(section(7, &exps));
        wasm.extend(section(10, &code));

        let mut c = WasmCandidate::new(&wasm, "wasi-rand".into(), 50_000_000, 50_000_000).unwrap();
        c.load_rom(&[0u8; 64]).unwrap();
        c.run_frame();
        assert!(
            c.last_frame_trapped(),
            "wasi_snapshot_preview1::random_get must trap per spec/ABI.md"
        );
    }
}
