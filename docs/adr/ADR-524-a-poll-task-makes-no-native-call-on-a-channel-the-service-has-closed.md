# ADR-524: A Poll Task Makes No Native Call on a Channel the Service Has Closed

**Date:** 2026-12-05
**Status:** Accepted
**Affects:** `crates/j2534-0404-service` (`src/service/native.rs`, `src/service.rs`, `src/service/events.rs`, `src/service/events_j1939_claim.rs`, `src/service/events_tp20_connection.rs`, `src/service/rpc_link.rs`, `src/service/rpc_misc.rs`, `src/service/rpc_module.rs`, `src/service/rpc_primitive.rs`); ADR-080, ADR-110, ADR-131, ADR-519

## Context

Each physical channel of the J2534 worker has a poll task, which reads the channel, sends its queued transmits and runs its timed duties. When the last link on a channel goes, the service removes the channel's `SharedChannel` entry, which drops the sender of the task's cancel signal, and then calls PassThruDisconnect under the `api` fence (ADR-110). The task looked at the cancel signal only between ticks. A tick that had already started could take the fence after the disconnect and call the library on the closed channel.

A read there answered ERR_INVALID_CHANNEL_ID, which the task counted as a hard channel error: it took the channel's links offline and marked the module not available with LOST_COMM_TO_VCI (ADR-131), so every later create or connect was refused until the client disconnected and reconnected the module. A `core-linux` run showed this: the next job's link was refused as a lost VCI about 70 ms after the previous job's channel was disconnected. A library may also give a closed channel's id to the next channel it opens, and a late call would then act on that channel.

Two fixes were possible: wait for the task to end before the disconnect, or have the task check, under the fence, whether the channel is still open. Waiting needs the teardown to give up locks the task may be waiting for (`shared_channels` above all, which the hard-error path takes), at every teardown site. A check under the fence needs no new lock order.

## Decision

1. The service holds a `PollStop` for each channel's poll task in the channel's `SharedChannel` entry. Dropping it ends the task's cancel signal and sets the channel's closed flag.
2. Every teardown drops the entry, and with it the `PollStop`, before it takes the `api` fence for PassThruDisconnect: link disconnect and destroy, the rollback of a failed connect, module disconnect and the worker's stop. Module disconnect and the stop take every entry out of `shared_channels` and keep only the channel ids.
3. The poll task reaches the library through a `ChannelApi`, never through the service-wide fence directly. `ChannelApi::lock` takes the fence and then reads the flag; when it is set, the lock is refused with `ChannelClosed` and no native call is made. Because the flag is read with the fence held, a task that gets the fence after the disconnect always sees it.
4. A refused read ends the task without the hard-error path. Every other refused call ends as it would have if the library had answered ERR_INVALID_CHANNEL_ID: `ChannelClosed` converts to that status, with a description saying the service refused the call, and a send fails as a transmit error. Cleanup that only undoes native state on the channel (reverting parameters, cancelling J1939 claims, tearing down TP2.0 connections, stopping repeat messages) is skipped, since the state ended with the channel. A TP2.0 broadcast periodic that the poll task stops when it suspends the link's transmits goes through the same check: the service's stop takes the poll task's `ChannelApi` when the poll task calls it, and a refused stop is finished as a message already gone.
5. A read that fails while the channel is open is still a hard channel error. The service now logs it as a warning with the channel, the native error and the links taken offline.

## Consequences

- A closed link no longer marks the module lost, and a late call cannot reach a channel that reused the id.
- A new native call in the poll task must go through `ChannelApi`; the type does not offer the service-wide fence except to tests.
- A new teardown site must drop the `SharedChannel` entry before its disconnect. The flag is set by the drop, so a site that keeps the entry alive across the disconnect brings the race back; the field's doc comment says so.
- The task still notices the cancel signal only between ticks. A tick that was under way when the channel closed runs its remaining non-native work, such as delivering frames it already read.
