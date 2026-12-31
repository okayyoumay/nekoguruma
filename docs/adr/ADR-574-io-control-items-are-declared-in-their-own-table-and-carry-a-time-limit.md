# ADR-574: IO Control Items Are Declared in Their Own Table and Carry a Time Limit

**Date:** 2026-12-25
**Status:** Accepted (item 2's enforcement of the limit by the agent decided by ADR-605, which also has the loader refuse a limit of 0)
**Affects:** `diag-ir` (`Service.control_time_limit_millis`, schema 24), `diag-frontend`
(`io_controls.csv`, `docs/csv-tables.md` 4.16, Starlark subset 3.1, the example ECU), design 8.2.2

## Context

A definition could declare data identifiers, routines and other services, but not an
InputOutputControlByIdentifier item (ISO 14229-1 (2026) 12.2). `services.csv` can name SID 0x2F,
but says nothing about the identifier, the control parameters, the control state, the enable mask
or how long a tool may keep control. A tool that drives an output must give it back, and the
definition is where the limit for one item is known.

## Decision

1. **A table of its own**, `io_controls.csv`, one row per item. A row names a `dids.csv` DID and
   reuses that DID's data record, since the control state has the format of the DID's data
   record (12.2.1). The converter lowers a row to ordinary `Service`s of SID 0x2F, one per
   control, selected in Starlark by their `did` and `control` constants. The agent and the
   workers treat them as any other service.
2. **`time_limit_ms` is required** and is the longest the tool may hold control of the item. The
   author sets it no longer than the ECU's own timer. The declaration part carries it as
   `Service.control_time_limit_millis`, on the services that take control only; nothing in the
   frontend enforces it. The agent is to enforce it, by matching SID plus DID and control
   parameter against the declared services, which is a change of its own.
3. **The IR schema version is 24.** A document of version 23 has no limit to read, so it is not
   accepted in place of one.
4. **`returnControl` is always generated**, so that every item that can be taken can be given
   back. It has the row's session and security level, like the services that take control.
5. **The enable mask is derived**, not declared: a record of two or more fields has a `mask`
   parameter with one bit per field, on every request form; a record of one field has none
   (12.2.2.3). Such a record has at most 56 fields: the mask is one request parameter, whose
   value the IR takes as a non-negative signed 64-bit integer, so the first field's bit of an
   8-byte mask could not be set.
6. **`services.csv` rejects SID 0x2F**, so that no IO control reaches a document without a time
   limit.

## Consequences

- The record must be one the converter can send: whole-byte fields. A control parameter narrower
  than a byte cannot be declared on its own, and an item has at most 56 parameters.
- The format assumes that an ECU whose record has several parameters supports the enable mask.
  An ECU that does not cannot be described.
- A service name in another table (`variant_patterns.csv`, `nrcs.csv` and the restart tables)
  cannot name an IO control service.
- Until the agent enforces the limit and returns control, a job that takes control relies on the
  procedure and on the ECU's session timeout to end it.
