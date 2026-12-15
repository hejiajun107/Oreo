# Kratos WASM for Oreo

[中文配置、示例和兼容范围](../../docs/zh-CN/kratos-wasm.md)

The matching Oreo executable embeds one copy of `kratos.wasm`. Set
`KratosWasm=yes` in the existing `[General]` section of a mod's `rulesmd.ini`.
The default is off. Start a new game. A log line reports the number of AE
definitions and effectors loaded. The demo adds four effectors to one
definition for HTNK. Its tint, size and health display expire after 150 ticks.

Merge [example.ini](example.ini) into an existing mod, or run the following
from the repository root with the path to your own unpacked stock rules and
a fresh mod directory.

```powershell
python -B wasm-ext/kratos/demo.py "D:/Rules/rulesmd.ini" "D:/Oreo/Game/Mods/KratosDemo"
```

Select KratosDemo or launch `Oreo.exe --mod KratosDemo` from the game directory.
The helper refuses to overwrite existing files. Retail files are not distributed.
The catalog fixture is a parser test containing mutually exclusive effects.

## Runtime

The scope follows the 44 registrations in
[KratosPP 38e0726](https://github.com/ra2diy/KratosPP/blob/38e072636b3bc58cd8755f758606a127e54b873e/src/Ext/EffectType/AttachEffectData.h).
[DPKratos-Lite 1701d1b](https://github.com/ChrisLv-CN/DPKratos-Lite/tree/1701d1bf49ca7a396ce3cfe7c9f110cd05697790)
was also checked for overlapping effect families. The implementation covers
core actions and selected INI keys. Legacy DLLs, full tag parity, specialized
trajectories, all inheritance flags and arbitrary HUD layouts are outside this
interface. The Chinese guide lists the supported behavior per family.

The guest has zero imports and a fixed two-page memory. The engine calls
`on_decide` in its metered simulation sandbox using a 160-byte event and a
196-byte result area described by [abi.rs](../../src/rules/kratos_ae/abi.rs).
All arithmetic crossing the ABI uses integers. Ratios use 10,000 per unit.
The guest selects actions and evaluates conditions, counters, thresholds and
cooldowns. The engine resolves typed IDs, issues native operations and owns
all state across calls. Selected constant-effect inputs are memoized only on
exact packet equality. World state and lockstep checksums include the ledger.

Use the same engine build, map, mod and scripts on each peer. Keep the names
of mod, map and UI scripts unchanged. The built-in guest uses its own slot.
Installing a loose copy as `rules.wasm` on a previous engine is unsupported.
Changing the checked-in binary requires recompiling the engine and updates
its multiplayer build identity.

## Rebuild and verify

From the repository root, use the `wasm32-unknown-unknown` target with rustc
1.100.1 (20ddd0171), Python 3.10+ and Node.js 18+.

```powershell
python -B wasm-ext/kratos/build.py --check
node wasm-ext/kratos/test.mjs
python -B wasm-ext/kratos/test_demo.py
python -B wasm-ext/kratos/package.py --out Oreo-Kratos-WASM.zip
```

Omit `--check` to regenerate the guest after editing its source. The packer
checks the artifact and compares the ID list in the tests, shared ABI and
documentation. It writes a new ZIP with the checked guest, guest source,
schema, usage guide, sample, helper, tests, license notices and SHA-256
manifest. The host integration lives in the Oreo source tree.

For engine tests in a full source checkout, set `RA2_DIR` to the local game
data and `VERA20K_REQUIRE_RETAIL_ASSETS=1`. A focused invocation is

```powershell
python -m tools.cargo_run -- test --locked --profile fast --no-default-features -p vera20k-core --lib --features test-focus,tests-rules-a-n,tests-sim-h-o kratos_wasm -- --test-threads=1
```
