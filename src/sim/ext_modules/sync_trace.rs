//! Optional, local evidence only. No callbacks, save data or network fields.
use super::{ExtModules, ModuleSource, fnv1a, page_digest};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::sync::{Mutex, OnceLock};
use vera20k_wasm_ext::triggers::EventRecord;

#[derive(Default)]
pub(super) struct Trace(OnceLock<Option<Mutex<Recorder>>>);

#[derive(Default, serde::Serialize)]
struct Calls {
    events: u64,
    event_order: u32,
    // The prefix explains small batches. The digest covers every event.
    first_events: Vec<(i32, i32, i64, i32, u32)>,
    draws: u64,
    random_order: u32,
}

fn mix(state: &mut u32, bytes: impl IntoIterator<Item = u8>) {
    for b in bytes {
        *state = (*state ^ u32::from(b)).wrapping_mul(0x01000193);
    }
}

struct Recorder {
    out: BufWriter<File>,
    calls: [Calls; 2],
    header: bool,
    failed: bool,
    page: Vec<u8>,
}

fn index(source: ModuleSource) -> usize {
    match source {
        ModuleSource::Mod => 0,
        ModuleSource::Map => 1,
    }
}

impl Trace {
    fn get(&self) -> Option<std::sync::MutexGuard<'_, Recorder>> {
        self.0
            .get_or_init(|| {
                if cfg!(target_arch = "wasm32") {
                    return None;
                }
                let path = std::env::var_os("OREO_LUA_SYNC_LOG").filter(|p| !p.is_empty())?;
                let file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(path)
                    .map_err(|e| log::warn!("Lua sync log unavailable: {e}"))
                    .ok()?;
                Some(Mutex::new(Recorder {
                    out: BufWriter::new(file),
                    calls: Default::default(),
                    header: false,
                    failed: false,
                    page: vec![0; vera20k_wasm_ext::PAGE_BYTES],
                }))
            })
            .as_ref()?
            .lock()
            .ok()
            .filter(|r| !r.failed)
    }

    pub(super) fn random(&self, source: ModuleSource, lo: i32, hi: i32, value: i32) {
        if let Some(mut r) = self.get() {
            let c = &mut r.calls[index(source)];
            c.draws += 1;
            mix(
                &mut c.random_order,
                [lo, hi, value].into_iter().flat_map(i32::to_le_bytes),
            );
        }
    }

    pub(super) fn events(&self, source: ModuleSource, batch: &[EventRecord]) {
        if let Some(mut r) = self.get() {
            let c = &mut r.calls[index(source)];
            for e in batch {
                let bytes = e.to_bytes();
                c.events += 1;
                mix(&mut c.event_order, bytes);
                if c.first_events.len() < 16 {
                    c.first_events.push((
                        e.kind,
                        e.key,
                        e.subject,
                        e.frame,
                        fnv1a(bytes.into_iter()),
                    ));
                }
            }
        }
    }
}

impl ExtModules {
    /// Read at the real network checksum boundary, including all memory pages
    /// rather than the 1/15 rolling sample. Never advance either random stream.
    pub(crate) fn trace_network_frame(&self, frame: u32, before: u32, checksum: u32) {
        let Some(mut r) = self.sync_trace.get() else {
            return;
        };
        if let Err(err) = r.record(self, frame, before, checksum) {
            r.failed = true;
            log::warn!("Stopped Lua sync logging: {err}");
        }
    }
}

impl Recorder {
    fn record(
        &mut self,
        modules: &ExtModules,
        frame: u32,
        before: u32,
        checksum: u32,
    ) -> std::io::Result<()> {
        if !self.header {
            let identities: Vec<_> = modules
                .slots
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "slot":s.source, "sha256":crate::util::sha256::sha256_hex(s.module.bytes())
                    })
                })
                .collect();
            writeln!(
                self.out,
                "{}",
                serde_json::json!({"format":1,"modules":identities})
            )?;
            self.header = true;
        }
        let mut slots = Vec::new();
        for slot in &modules.slots {
            let rng = slot.rng.logical_view();
            let words = fnv1a(rng.words.iter().flat_map(|w| w.to_le_bytes()));
            let mut pages = Vec::new();
            for at in (0..slot.module.memory_len()).step_by(self.page.len()) {
                if !slot.module.read_memory(at, &mut self.page) {
                    return Err(std::io::Error::other("could not read a module page"));
                }
                pages.push(page_digest(&self.page));
            }
            slots.push(serde_json::json!({
                "slot":slot.source, "calls":self.calls[index(slot.source)],
                "rng":[u32::from(rng.disabled),rng.index_a as u32,rng.index_b as u32,words],
                "started":slot.started, "disabled":slot.disabled.is_some(),
                "ops":slot.frame_ops_used, "budget":slot.frame_budget,
                "globals":fnv1a(slot.module.globals().iter().flat_map(|g|g.to_le_bytes())),
                "pages":pages
            }));
        }
        self.calls = Default::default();
        writeln!(
            self.out,
            "{}",
            serde_json::json!({"frame":frame,"before":before,
            "slots":slots,"digests":modules.checksum_digests().collect::<Vec<_>>(),"checksum":checksum})
        )?;
        self.out.flush()
    }
}
