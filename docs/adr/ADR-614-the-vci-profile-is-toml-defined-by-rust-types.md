# ADR-614: The VCI Profile Is TOML Defined by Rust Types

**Date:** 2027-01-01
**Status:** Accepted
**Affects:** design 9.3, `crates/ngr-vci-profile`, `schemas/` (the VCI profile's schema and
example removed), `crates/agent/src/launch.rs` and `crates/agent/docs/ngr-agent.md` (the
`--api` names)

## Context

Design 9.3 describes the VCI profile: a file, installed by an administrator outside this
software (ADR-228), that declares how to handle one kind of VCI. Its only definition was a JSON
Schema, `schemas/vci-profile.schema.json`, with camelCase keys, and a JSON example. No code read
it.

The other files an administrator installs on a device are TOML with snake_case keys: the
agent's installation file `agent.toml`, the worker services' `config.toml` and the hardware
profile of the real-hardware checks. A VCI profile in JSON would be the one file in another format, and its keys would be
spelt differently from the worker configuration that sits beside it and covers related settings
(design 9.3 "Distribution"). The schema could also not be checked by anything in the build: no
code validated a file against it, and the Rust code that will read profiles would have had to
restate it as types and keep the two in step.

## Decision

1. **TOML, snake_case.** A VCI profile is a TOML file. Its keys and its enumerated values are
   snake_case (`long_size`, `"stdcall_suffix"`, `"device_thread"`). Its tables are the rows of
   design 9.3's table that the JSON schema had (`[match]`, `[standard]`, `[abi]`,
   `[capabilities]`, `[[comparam_mapping]]`, `[quirks]`, `[constraints]`, `[operations]`), with
   the same fields and defaults; integers are unsigned.
2. **The Rust types are the format.** The `ngr-vci-profile` crate's types define the format,
   and there is no schema file. The JSON schema and its example are removed; a TOML example in
   the crate is read by its tests, so it cannot drift from the types.
3. **Strict reading.** A key the types do not know is refused at every level, so a misspelt key
   fails instead of doing nothing. `VciProfile::from_toml_str` also checks what the types cannot
   express: `schema_version` is 1, `long_size` is 4 or 8, `struct_alignment` is 1, 2, 4 or 8,
   and `max_channels` is at least 1.
4. **A mapping names what its target needs.** `[[comparam_mapping]]` is tagged by `target`:
   `connect_flag` requires `flag_bit`, `ioctl` requires `ioctl_id` and `parameter_id` (with
   `scale` 1 when left out), `ignore` takes neither, and a field of another target is refused.
   The JSON schema allowed any of them on any entry; a mapping missing its flag bit could only
   fail later, where it is used.
5. **Who uses which rows.** Design 9.3 states the split: the agent uses the rows it judges with
   (timing, whether a D-PDU library forwards every pending), and the worker services the rows
   that absorb their API's differences (ABI overrides, the COMPARAM mapping, quirks). The agent
   does not branch on the worker. One crate holds the whole format so both sides read the same
   file with the same checks.

## Consequences

- A new profile field is a change to the crate's types, its documentation and its example, in
  one place, and it cannot be added to a file without the reader knowing it.
- The format has no table for design 9.3's timing row, which the JSON schema lacked too; it
  has no field for whether a D-PDU library forwards every pending (ADR-355) or for an expected
  signer (ADR-278). Each comes as a field together with the code that reads it.
- This ADR changes only the format. No code finds, matches or reads a profile on a device, and
  `match.name_pattern` is read as text, not compiled as a regular expression.
