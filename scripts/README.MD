# IDL Distill Scripts Guide

## Project 0 explorer metadata

`./scripts/build-program.sh marginfi mainnet` and
`./scripts/build-program.sh marginfi staging` set the generated JSON IDL's
`metadata.name` to `project0` after a successful Anchor build. The release workflow
uses this helper before uploading the IDL buffer. Rust module/crate names, program
addresses, account layouts, instruction discriminators, and generated TypeScript
type names remain unchanged.

When building with Anchor directly, prepare the JSON before publishing it:

```sh
python3 scripts/prepare_program_idl.py target/idl/marginfi.json
```

Run the IDL preservation checks with:

```sh
python3 -m unittest discover -s scripts -p 'test_prepare_program_idl.py'
```

The updated embedded `security_txt!` values take effect only after upgrading the
program binary. Publish the prepared IDL separately for both mainnet
(`MFv2hWf31Z9kbCa1snEPYctwafyhdvnV7FZnsebVacA`) and staging
(`stag8sTKds2h4KzjUw3zKTsxbqvT4XKHdaR9X9E6Rct`) through the team's normal
authority/multisig process. An IDL name change does not rename existing SDK exports.

LST token metadata is independent of the lending program and its IDL. After the
app team publishes the replacement JSON and logo on the Project 0 domain, the
LST metadata update authority must update the Metaplex metadata URI for mint
`LSTxxxnJzKDFSLr4dUkPcmCf5VyryEqzPLz5j4bpxFp` to the new JSON URL.
Merging or deploying this repository does not perform that token metadata update.

## IDL layout

The repo now keeps two IDL sets:

- `idls/`: canonical macro IDs used by `declare_program!` in Rust mock crates. Don't change this
  folder name, because anchor looks for it explicitly in the macro.
  - `idls/kamino_lending.json` is the minimal Kamino lending IDL.
  - `idls/kamino_farms.json` is the minimal Kamino farms IDL.
- `idls-complete/`: full IDs used by TS tests.
  - `idls-complete/kamino_lending.json` and `idls-complete/kamino_farms.json` stay full.
  - Drift/JupLend files are currently the same in both folders.

Important: do **not** keep a local `programs/kamino-mocks/idls/` directory. Anchor's
`declare_program!` resolves the nearest `idls/` folder up the directory tree; a local mock
directory will override workspace-root `idls/` and can cause generated CPI type mismatches (for
example `FarmsAccounts` vs `DepositFarmsAccounts`).

## Kamino minimal distillation workflow

Use `distill_kamino_macro_idl.py` to generate minimal Kamino IDLs for macro generation.

### 1. Fetch raw Kamino lending IDL

`./scripts/update_idls.sh` does this for every venue. To do it by hand:

```bash
curl -sSfL https://raw.githubusercontent.com/Kamino-Finance/klend-sdk/master/src/idl/klend.json -o k_lend_idl_xxx.json
```

> **Deployment check required:** `update_idls.sh` fetches the IDL from the GitHub `master`/`main`
> branch but dumps the executable from mainnet RPC. Before committing generated fixtures, MAKE SURE
> that the IDL is the code actually deployed to the target mainnet program (and not an unreleased or
> newer branch revision). Do not assume the `.so` and IDL match merely because both were fetched
> successfully.

### 2. Refresh `idls-complete/` first (full IDs)

Make sure the full IDL is in `idls-complete/` before rewriting the minimal one in `idls/`.

Example copy:

```bash
cp scripts/raw_idl/k_lend_idl_xxx.json idls-complete/kamino_lending_raw.json
```

If needed, convert/fetch your final full file and write it to:

```bash
idls-complete/kamino_lending.json
```

Note: Kamino's IDL is in a legacy format with various compatibility issues; `update_idls.sh` runs
`anchor idl convert` on it to create a useable version for the TS side.

### 3. Generate minimal canonical IDs in `idls/`

From repo root:

```bash
./scripts/distill_kamino_macro_idl.py \
  --input scripts/raw_idl/k_lend_idl_xxx.json \
  --output idls/kamino_lending.json \
  --profile lending
```

For farms:

```bash
./scripts/distill_kamino_macro_idl.py \
  --input idls-complete/kamino_farms.json \
  --output idls/kamino_farms.json \
  --profile farms
```

### 4. Validate macro compile path

`declare_program!` in `kamino-mocks` should compile directly against `idls/*.json`:

```bash
cargo check -p kamino-mocks
```

### Notes

- The distiller auto-detects raw IDLs (missing instruction discriminators) and runs `anchor idl
  convert` before pruning.
- Output keeps CPI-relevant instructions and required arg types only.
- Anchor reuses the first generated composite type when account layouts are identical, which then
  would cause TS to complaint about duplicate types. This is particularly relevant for Kamino, where
  there is more than one FarmsAccount. We sidestep this annoyance by splitting duplicates like this
  into one type per instruction, e.g. a `DepositFarmsAccounts`.
- TS code should import from `idls-complete/` when full/mainnet-like IDL behavior is required.
- Follow the Deployment check required notes when fetching new IDLs.

## Drift + JupLend minimal distillation workflow

Use `distill_drift_juplend_macro_idl.py` to generate minimal Drift/JupLend IDLs for macro
generation.

These inputs are expected to already be in modern Anchor-IDL JSON format. The script does not run
`anchor idl convert`.

### 1. Distill Drift (minimal canonical output)

```bash
./scripts/distill_drift_juplend_macro_idl.py \
  --input scripts/raw_idl/drift_idl_xxx.json \
  --output idls/drift.json \
  --profile drift
```

### 2. Distill JupLend Earn (minimal canonical output)

```bash
./scripts/distill_drift_juplend_macro_idl.py \
  --input scripts/raw_idl/juplend_earn_xxx.json \
  --output idls/juplend_earn.json \
  --profile juplend
```

### 3. Keep full IDs in `idls-complete/`

TS tests should continue importing full IDs from `idls-complete/`:

- `idls-complete/drift.json`
- `idls-complete/juplend_earn.json`

At the moment, some IDLs may still be identical between `idls/` and `idls-complete/` until they are
fully split by tooling.
