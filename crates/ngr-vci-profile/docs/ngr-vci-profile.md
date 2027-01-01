# ngr-vci-profile

The format of a VCI profile (design 9.3): a TOML file that declares how to handle one kind of VCI.
The Rust types in `src/lib.rs` are the format; there is no separate schema file (ADR-614).
[`example.toml`](../example.toml) is a complete profile, and the crate's tests read it.

## Reading a profile

`VciProfile::from_toml_str` parses the text and checks it. It refuses:

- a key the types do not know, at any level (a misspelt key is an error, not a setting that does
  nothing), and a value outside an enumeration;
- a `[[comparam_mapping]]` entry without the field its `target` needs (`flag_bit` for
  `connect_flag`; `ioctl_id` and `parameter_id` for `ioctl`) or with a field another target uses;
- a `schema_version` other than 1;
- `abi.long_size` other than 4 or 8, `abi.struct_alignment` other than 1, 2, 4 or 8, and
  `capabilities.max_channels` of 0.

It does not compile `match.name_pattern` as a regular expression, since no code matches profiles
against discovered VCIs.

## Keys

Every key is snake_case, and so is every enumerated value (`"stdcall_suffix"`,
`"device_thread"`, `"ecu_only"`). Only `schema_version`, `[match]` and `[standard]` with its
`kind` are required; `[match]` may be empty.

| Table | Keys | Left out |
|---|---|---|
| top level | `schema_version` | required |
| `[match]` | `vendor`, `name_pattern`, `library_file_name` | each matches anything |
| `[standard]` | `kind` (`"j2534"` or `"dpdu"`, the agent's `--api` names), `version` | `kind` is required |
| `[abi]` | `long_size`, `calling_convention` (`"c"`, `"stdcall"`), `struct_alignment`, `symbol_decoration` (`"none"`, `"stdcall_suffix"`) | the inferred value (design 7.1.2) |
| `[capabilities]` | `protocols`, `baud_rates`, `max_channels`, `concurrent_open`, `button_events`, `reads_battery_voltage` | empty lists, no limit, `false`, `false`, `true` |
| `[[comparam_mapping]]` | `comparam`, `target` (`"connect_flag"`, `"ioctl"`, `"ignore"`), `flag_bit`, `ioctl_id`, `parameter_id`, `scale` | `scale` is 1 |
| `[quirks]` | `init_sequence`, `reopen_after_error`, `[[quirks.post_call_delays]]` (`api`, `delay_millis`), `[[quirks.unsupported_apis]]` (`api`, `fallback`) | empty; an unsupported API with no `fallback` turns the feature off |
| `[constraints]` | `thread_affinity` (`"device_thread"`, `"single_thread"`, `"free"`), `min_monitor_period_millis`, `ring_buffer_default_seconds` | `"device_thread"`, none, 60 |
| `[operations]` | `machine_mode_supported`, `signature_verifier` (`"library"`, `"adapter"`, `"ecu_only"`), `firmware_update` (`"vendor_tool_only"`) | `true`, `"ecu_only"`, `"vendor_tool_only"` |

## Users

The agent and the worker services do not read profiles. Design 9.3 splits the rows between the agent, which uses those it
judges with, and the worker services, which use those that absorb their API's differences.
