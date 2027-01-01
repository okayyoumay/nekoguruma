use super::*;

const EXAMPLE: &str = include_str!("../example.toml");

fn with(extra: &str) -> String {
    format!("schema_version = 1\n{extra}\n[match]\n[standard]\nkind = \"dpdu\"\n")
}

#[test]
fn the_example_profile_reads_as_written() {
    let p = VciProfile::from_toml_str(EXAMPLE).unwrap();
    assert_eq!(p.matches.vendor.as_deref(), Some("Example Tool Co."));
    assert_eq!(p.matches.name_pattern.as_deref(), Some(r"^EX-\d{4}$"));
    assert_eq!(p.standard.kind, StandardKind::J2534);
    assert_eq!(p.abi.long_size, Some(4));
    assert_eq!(p.abi.calling_convention, Some(CallingConvention::Stdcall));
    assert_eq!(
        p.abi.symbol_decoration,
        Some(SymbolDecoration::StdcallSuffix)
    );
    assert_eq!(p.abi.struct_alignment, None);
    assert_eq!(p.capabilities.max_channels, Some(2));
    assert_eq!(
        p.comparam_mapping,
        vec![
            ComparamMapping::ConnectFlag {
                comparam: "CP_CanPhysReqId".into(),
                flag_bit: 0
            },
            ComparamMapping::Ioctl {
                comparam: "CP_P2Max".into(),
                ioctl_id: 2,
                parameter_id: 65,
                scale: 0.5
            },
            ComparamMapping::Ignore {
                comparam: "CP_VendorSpecific".into()
            },
        ]
    );
    assert_eq!(
        p.quirks.post_call_delays,
        vec![PostCallDelay {
            api: "PassThruConnect".into(),
            delay_millis: 50
        }]
    );
    assert_eq!(
        p.quirks.unsupported_apis[0].fallback.as_deref(),
        Some("polling_loop")
    );
    assert_eq!(p.quirks.reopen_after_error, vec![8]);
    assert_eq!(p.constraints.min_monitor_period_millis, Some(20));
    assert_eq!(p.operations.signature_verifier, SignatureVerifier::EcuOnly);
}

#[test]
fn sections_left_out_take_their_defaults() {
    let p = VciProfile::from_toml_str(&with("")).unwrap();
    assert_eq!(p.standard.kind, StandardKind::Dpdu);
    assert_eq!(p.matches, Match::default());
    assert_eq!(p.abi, Abi::default());
    assert!(p.capabilities.reads_battery_voltage);
    assert!(!p.capabilities.concurrent_open);
    assert!(p.comparam_mapping.is_empty());
    assert_eq!(p.constraints.thread_affinity, ThreadAffinity::DeviceThread);
    assert_eq!(p.constraints.ring_buffer_default_seconds, 60);
    assert!(p.operations.machine_mode_supported);
    assert_eq!(p.operations.firmware_update, FirmwareUpdate::VendorToolOnly);
}

#[test]
fn an_ioctl_mapping_without_a_scale_scales_by_one() {
    let text = format!(
        "{}\n[[comparam_mapping]]\ncomparam = \"CP_P2Max\"\ntarget = \"ioctl\"\nioctl_id = 2\nparameter_id = 65\n",
        with("")
    );
    let p = VciProfile::from_toml_str(&text).unwrap();
    assert!(matches!(p.comparam_mapping[0], ComparamMapping::Ioctl { scale, .. } if scale == 1.0));
}

#[test]
fn unknown_keys_are_refused_at_every_level() {
    for (what, text) in [
        ("top level", with("colour = \"red\"")),
        (
            "match",
            with("").replace("[match]", "[match]\nname = \"EX\""),
        ),
        ("abi", format!("{}\n[abi]\nlongSize = 4\n", with(""))),
        (
            "standard",
            with("").replace("kind = \"dpdu\"", "kind = \"dpdu\"\nedition = 2022"),
        ),
        (
            "capabilities",
            format!("{}\n[capabilities]\nmaxChannels = 2\n", with("")),
        ),
        (
            "ignore mapping",
            format!(
                "{}\n[[comparam_mapping]]\ncomparam = \"X\"\ntarget = \"ignore\"\nflag_bit = 1\n",
                with("")
            ),
        ),
        (
            "connect_flag mapping",
            format!(
                "{}\n[[comparam_mapping]]\ncomparam = \"X\"\ntarget = \"connect_flag\"\nflag_bit = 1\nscale = 2.0\n",
                with("")
            ),
        ),
        (
            "ioctl mapping",
            format!(
                "{}\n[[comparam_mapping]]\ncomparam = \"X\"\ntarget = \"ioctl\"\nioctl_id = 2\nparameter_id = 65\nflag_bit = 1\n",
                with("")
            ),
        ),
        (
            "quirks",
            format!("{}\n[quirks]\ninitSequence = []\n", with("")),
        ),
        (
            "post-call delay",
            format!(
                "{}\n[[quirks.post_call_delays]]\napi = \"PassThruConnect\"\ndelay_millis = 50\ndelayMs = 50\n",
                with("")
            ),
        ),
        (
            "unsupported API",
            format!(
                "{}\n[[quirks.unsupported_apis]]\napi = \"PassThruReadVersion\"\nreplacement = \"none\"\n",
                with("")
            ),
        ),
        (
            "constraints",
            format!("{}\n[constraints]\nthreadAffinity = \"free\"\n", with("")),
        ),
        (
            "operations",
            format!("{}\n[operations]\nmachineModeSupported = true\n", with("")),
        ),
    ] {
        let err = VciProfile::from_toml_str(&text).expect_err(what);
        let ProfileError::Parse(cause) = &err else {
            panic!("{what}: expected a parse error, got {err:?}");
        };
        assert!(
            cause.message().starts_with("unknown field"),
            "{what}: refused for another reason: {cause}"
        );
    }
}

#[test]
fn a_mapping_missing_the_field_its_target_needs_is_refused() {
    let text = format!(
        "{}\n[[comparam_mapping]]\ncomparam = \"X\"\ntarget = \"connect_flag\"\n",
        with("")
    );
    assert!(matches!(
        VciProfile::from_toml_str(&text),
        Err(ProfileError::Parse(_))
    ));
}

#[test]
fn camel_case_values_are_refused() {
    let text = format!(
        "{}\n[constraints]\nthread_affinity = \"deviceThread\"\n",
        with("")
    );
    assert!(matches!(
        VciProfile::from_toml_str(&text),
        Err(ProfileError::Parse(_))
    ));
}

#[test]
fn another_schema_version_is_refused() {
    let text = with("").replace("schema_version = 1", "schema_version = 2");
    assert!(matches!(
        VciProfile::from_toml_str(&text),
        Err(ProfileError::SchemaVersion { found: 2 })
    ));
}

#[test]
fn out_of_range_abi_values_and_channel_counts_are_refused() {
    for (field, section) in [
        ("abi.long_size", "[abi]\nlong_size = 2"),
        ("abi.struct_alignment", "[abi]\nstruct_alignment = 3"),
        (
            "capabilities.max_channels",
            "[capabilities]\nmax_channels = 0",
        ),
    ] {
        let text = format!("{}\n{section}\n", with(""));
        match VciProfile::from_toml_str(&text) {
            Err(ProfileError::Value { field: f, .. }) => assert_eq!(f, field),
            other => panic!("{field}: {other:?}"),
        }
    }
    for (long_size, alignment) in [(4, 1), (8, 2), (4, 4), (8, 8)] {
        let text = format!(
            "{}\n[abi]\nlong_size = {long_size}\nstruct_alignment = {alignment}\n",
            with("")
        );
        assert!(
            VciProfile::from_toml_str(&text).is_ok(),
            "{long_size} {alignment}"
        );
    }
}
