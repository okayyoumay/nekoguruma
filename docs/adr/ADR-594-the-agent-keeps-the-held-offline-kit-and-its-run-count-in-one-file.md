# ADR-594: The Agent Keeps the Held Offline Kit and Its Run Count in One File

**Date:** 2026-12-28
**Status:** Accepted
**Affects:** design 5.7.2; revises ADR-523 item 3; `crates/agent` (`offline_kit::store`, `deadline`, `registration::record`), `crates/agent/docs/ngr-agent.md`, `crates/agent/docs/operational-log.md`

## Context

ADR-523 item 3 bounds a kit to 24 hours and at most 100 runs and has each run counted in the journal before it starts. The journal (ADR-244) is one file per job and generation. A count taken from it would need every run's journal to be found and read for as long as the kit is held, and the agent would still have to keep the kit itself somewhere to know which one is held. A redelivery of the held kit, a restart and a clock set back must none of them give runs or time back.

## Decision

1. **One file per agent.** The held kit and its count are in `<state>/registration/<agent-id>.offline-kit.v1.json`: the format version, the agent ID, the signed kit envelope in base64 and the number of runs counted. It is replaced whole (a synced temporary file, a rename, a directory sync), and the store holds the lock file `offline-kit.lock` while it is open. This replaces ADR-523 item 3's count in the journal.
2. **Keeping a kit.** The store takes a kit that the gate opened and the judgement passed (ADR-593). With none held it is kept with no runs. The held envelope delivered again keeps the count. A kit issued later than the held one replaces it and starts with no runs. Any other kit, one of an equal issue time included, is refused and the held one stays. A kit that does not open under the store's key and agent ID changes nothing. Issue times are whole seconds, so the server must give each replacement kit for an agent a strictly later issue time than the one before; a kit issued in the same second, or after the server's clock stepped back, is refused as stale.
3. **Every read opens the envelope again.** The stored envelope passes the kit's gate on each read, under the current instruction key. A file that does not parse, has another version or agent ID, or whose envelope does not open is an error. The agent never repairs, deletes or overwrites it, since each of those could give runs back.
4. **Expiry.** Every kit offered for keeping that opens under the store's key and agent ID raises ADR-486's issue-time mark to its issue time, whether it is kept or not: the mark is raised and synced before the store is read, so a stale kit raises it too, as does one offered to a store that does not read back. A run is refused when the expiry is at or before the later of the device clock and the mark, by the function that judges a start deadline.
5. **Count before the run.** Under one lock the store reads the file again, refuses an expired or exhausted kit, writes the count plus one, and only then returns the permission to run. A write that fails permits nothing.

## Consequences

- A clock set back extends a kit only as far as ADR-486 allows: back to the latest issue time the agent has verified. A kit whose expiry was passed by the clock alone, with no later issue time seen, is usable again after the clock is set back.
- A kit whose issue time is far in the future raises the mark, as such a job instruction does (ADR-486).
- A store that does not read back stays until the agent is registered again (a new agent ID names a new file) or an operator removes the file, which also forgets the count.
- A run can be counted and never start: a crash after the write, or a directory sync that fails after the rename.
- The journal does not carry the count, so a kit run's journal alone does not show how many runs its kit has had.
