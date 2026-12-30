//! The services of a variant's document, their fields, the nested layouts those fields reach and
//! the variant patterns (`docs/csv-tables.md` sections 3, 4.2 and 4.5 to 4.10, and section 5).
//!
//! [`Index`] assigns the ids section 3 defines over the whole definition, so a row has the same
//! id in every variant's document, and converts each conversion once; [`Index::variant`] then
//! builds one variant's part.

use std::collections::{BTreeMap, HashMap, HashSet};

use diag_ir::declaration::{
    ByteOrder, CompuLinearT, CompuRationalT, CompuScaleLinearT, CompuT, CompuTableInterpT,
    CompuTextTableT, DataKind, FieldT, GroupT, InterpPointT, LayoutT, LengthKind, LinearScaleT,
    NegativeResponseT, Placement, PositiveResponseT, RepeatCount, RepeatT, RequestT, SelectCaseT,
    SelectT, ServiceT, ShapeT, Termination, TextEntryT, VariantPatternT,
};

use diag_ir::{
    IdentityKind, IdentitySources, Precondition, PreconditionKind, Preconditions, RecoveryTiming,
    Satisfied, Source,
};

use crate::star::{FlashFacts, IndexedService, RequestConstant, RequestIndex};
use crate::tables::rows::{
    self, ConversionKind, ConversionRow, FieldRow, FieldType, Length, RoutinePart, Terminator,
    Timing,
};
use crate::tables::{
    Constant, Definition, Generated, IoControl, ServiceName, constant_bytes, constant_value, values,
};

/// The services, layouts and variant patterns of one variant's document.
pub(super) struct VariantPart {
    pub services: Vec<ServiceT>,
    pub layouts: Vec<LayoutT>,
    pub patterns: Vec<VariantPatternT>,
}

type FieldKey<'a> = (&'a rows::Container, &'a str);

/// Ids and conversions shared by every variant's document.
pub(super) struct Index<'a> {
    definition: &'a Definition,
    /// The IR id of each `fields.csv` row; a constant has none (section 3).
    field_ids: Vec<Option<u32>>,
    /// `fields.csv` rows by container and name.
    fields_by_name: HashMap<FieldKey<'a>, usize>,
    /// `fields.csv` rows of each container, in row order.
    fields_by_container: HashMap<&'a rows::Container, Vec<usize>>,
    /// The `repeats.csv` row of each `repeat` field, with its marker's id (0 without a marker).
    repeats: HashMap<FieldKey<'a>, (usize, u32)>,
    /// The `select_cases.csv` rows of each `select` field, in row order.
    cases: HashMap<FieldKey<'a>, Vec<usize>>,
    layout_ids: HashMap<&'a str, u32>,
    compus: HashMap<&'a str, CompuT>,
    unit_ids: HashMap<&'a str, u32>,
    text_ids: HashMap<&'a str, u32>,
    service_ids: HashMap<ServiceName, u32>,
    /// The ids of each `io_controls.csv` row's services, in [`IoControl::ALL`] order. Kept by
    /// row, not by name: rows of different variants may name one DID.
    io_service_ids: Vec<[Option<u32>; 4]>,
    /// The enable mask of each `io_controls.csv` row whose record has several fields.
    masks: Vec<Option<FieldT>>,
}

/// A variant's `nrcs.csv` rows: those naming a service, by service, and the variant-wide ones.
#[derive(Default)]
struct Nrcs<'a> {
    own: HashMap<&'a ServiceName, Vec<usize>>,
    wide: Vec<usize>,
}

/// One service of a document, as the tables define or generate it.
struct ServiceSpec<'a> {
    id: u32,
    name: ServiceName,
    sid: u8,
    session: u8,
    security: u8,
    timing: &'a Timing,
    /// The generated constants that open the request and response prefixes.
    generated_prefix: Vec<u8>,
    /// The containers of the request and response fields, if they have any.
    request: Option<rows::Container>,
    response: Option<rows::Container>,
    /// The bytes between the message's usual start of those containers and this service's:
    /// the inputOutputControlParameter of an IO control service.
    shift: u32,
    /// The `io_controls.csv` row whose enable mask, if it has one, ends the request.
    mask_of: Option<usize>,
    /// `Service.control_time_limit_millis`.
    control_time_limit: u32,
    /// `Service.settling_nrcs`: those of a returnControl or a stop service.
    settling_nrcs: &'a [u8],
}

impl<'a> Index<'a> {
    pub(super) fn new(definition: &'a Definition) -> Self {
        let tables = &definition.tables;
        let mut next = 0u32;
        let mut take = || {
            next += 1;
            next
        };
        let field_ids: Vec<Option<u32>> = tables
            .fields
            .iter()
            .map(|f| f.constant.is_none().then(&mut take))
            .collect();
        let mut fields_by_name = HashMap::new();
        let mut fields_by_container: HashMap<&rows::Container, Vec<usize>> = HashMap::new();
        for (i, f) in tables.fields.iter().enumerate() {
            fields_by_name.insert((&f.container, f.name.as_str()), i);
            fields_by_container.entry(&f.container).or_default().push(i);
        }
        // Marker fields follow the `fields.csv` rows, in `repeats.csv` row order.
        let repeats = tables
            .repeats
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let marker = match r.count {
                    rows::RepeatCount::Marker { .. } => take(),
                    _ => 0,
                };
                ((&r.container, r.field.as_str()), (i, marker))
            })
            .collect();
        // Enable masks follow the markers, in `io_controls.csv` row order.
        let masks = tables
            .io_controls
            .iter()
            .map(|r| {
                let record = rows::Container::Did(r.did.clone());
                let parameters = fields_by_container.get(&record).map_or(0, Vec::len);
                (parameters > 1).then(|| enable_mask(take(), parameters))
            })
            .collect();
        let mut cases: HashMap<FieldKey, Vec<usize>> = HashMap::new();
        for (i, c) in tables.select_cases.iter().enumerate() {
            cases
                .entry((&c.container, c.field.as_str()))
                .or_default()
                .push(i);
        }
        let layout_ids = (1..)
            .zip(&tables.layouts)
            .map(|(id, l)| (l.name.as_str(), id))
            .collect();
        let unit_ids = tables
            .units
            .iter()
            .map(|u| (u.key.as_str(), u.id))
            .collect();
        let text_ids: HashMap<&str, u32> = tables
            .texts
            .iter()
            .map(|t| (t.key.as_str(), t.id))
            .collect();
        // Each conversion's scale rows, in row order, gathered in one pass.
        let mut scales: HashMap<&str, Vec<&rows::ConversionScaleRow>> = HashMap::new();
        for s in &tables.conversion_scales {
            scales.entry(s.conversion.as_str()).or_default().push(s);
        }
        let compus = tables
            .conversions
            .iter()
            .map(|c| {
                let rows = scales.get(c.name.as_str()).map_or(&[][..], Vec::as_slice);
                (c.name.as_str(), compu(c, rows, &text_ids))
            })
            .collect();
        // Services, then DID services (read before write), then routine services (start, stop,
        // results), then IO control services; only generated services take an id (section 3).
        let mut service_ids = HashMap::new();
        let mut next_service = 0u32;
        let mut add = |name: &str, generated: Option<Generated>| {
            next_service += 1;
            service_ids.insert(
                ServiceName {
                    name: name.to_owned(),
                    generated,
                },
                next_service,
            );
        };
        for s in &tables.services {
            add(&s.name, None);
        }
        for d in &tables.dids {
            for (on, generated) in [(d.read, Generated::Read), (d.write, Generated::Write)] {
                if on {
                    add(&d.name, Some(generated));
                }
            }
        }
        for r in &tables.routines {
            for (on, generated) in [
                (r.start, Generated::Start),
                (r.stop, Generated::Stop),
                (r.results, Generated::Results),
            ] {
                if on {
                    add(&r.name, Some(generated));
                }
            }
        }
        let io_service_ids = tables
            .io_controls
            .iter()
            .map(|r| {
                IoControl::ALL.map(|control| {
                    r.generates(control).then(|| {
                        next_service += 1;
                        next_service
                    })
                })
            })
            .collect();
        Self {
            io_service_ids,
            masks,
            definition,
            field_ids,
            fields_by_name,
            fields_by_container,
            repeats,
            cases,
            layout_ids,
            compus,
            unit_ids,
            text_ids,
            service_ids,
        }
    }

    /// The services, layouts and variant patterns of the document of `variant`, an index into
    /// `variants.csv`.
    /// The services of `variant` as `diag.request` selects among them (5.3, ADR-313): each one's
    /// IR id and SID, whether `routines.csv` generated it, and its request constants by name.
    pub(super) fn request_index(&self, variant: usize) -> RequestIndex {
        let tables = &self.definition.tables;
        let services = self
            .specs(variant)
            .iter()
            .map(|spec| {
                let mut constants = Vec::new();
                if let Some(Generated::Read | Generated::Write | Generated::IoControl(_)) =
                    spec.name.generated
                {
                    let did = &spec.generated_prefix;
                    let did = u64::from(u16::from_be_bytes([did[0], did[1]]));
                    constants.push(("did".to_owned(), RequestConstant::Uint(did)));
                }
                if let Some(Generated::IoControl(control)) = spec.name.generated {
                    let control = u64::from(control.parameter());
                    constants.push(("control".to_owned(), RequestConstant::Uint(control)));
                }
                for &i in spec
                    .request
                    .as_ref()
                    .and_then(|c| self.fields_by_container.get(c))
                    .into_iter()
                    .flatten()
                {
                    let f = &tables.fields[i];
                    if let Some(value) = f.constant.as_deref() {
                        let value = match constant_value(f, value).expect("a valid constant") {
                            Constant::Integer(v) => RequestConstant::Uint(v),
                            Constant::Bytes(bytes) => RequestConstant::Bytes(bytes),
                        };
                        constants.push((f.name.clone(), value));
                    }
                }
                IndexedService {
                    service_id: spec.id,
                    sid: spec.sid,
                    routine: matches!(
                        spec.name.generated,
                        Some(Generated::Start | Generated::Stop | Generated::Results)
                    ),
                    constants,
                }
            })
            .collect();
        let protocol = &tables.protocols[self.definition.variants[variant].protocols[0]];
        let profile = crate::profile::get(&protocol.application_layer)
            .expect("resolving checks that a profile ships for every protocol's layer");
        let (identity, preconditions) = self.restart(variant);
        let flash = self.definition.variants[variant]
            .flash_sessions
            .iter()
            .map(|&i| {
                let row = &tables.flash_sessions[i];
                FlashFacts {
                    session: row.id,
                    timing: match (
                        row.session_timeout_ms,
                        row.teardown_margin_ms,
                        row.ecu_startup_ms,
                        row.confirmation_window_ms,
                    ) {
                        (Some(session), Some(teardown), Some(startup), Some(confirmation)) => {
                            Some(RecoveryTiming {
                                session_timeout_millis: session,
                                teardown_margin_millis: teardown,
                                ecu_startup_millis: startup,
                                confirmation_window_millis: confirmation,
                            })
                        }
                        _ => None,
                    },
                    version_read_retries: row.version_read_retries,
                    no_application_nrc: row.no_application_nrc,
                }
            })
            .collect();
        RequestIndex {
            services,
            profile,
            identity,
            preconditions,
            flash,
        }
    }

    /// The identity sources and preconditions of `variant` (4.13, 4.14, ADR-336 item 1), as
    /// every program lowered for it carries them. A source is the field's `Field.id` of the
    /// generated read's `Service.id` in the document (section 3), the key the agent's source
    /// table is built over.
    fn restart(&self, variant: usize) -> (IdentitySources, Preconditions) {
        let tables = &self.definition.tables;
        let rows = &self.definition.variants[variant];
        let source = |source: &rows::SourceRef| match source {
            rows::SourceRef::Input(input) => Source::RuntimeInput(*input),
            rows::SourceRef::Service { service, field } => {
                // Resolving checked that the service is a DID read of one field with this name.
                let did = rows::Container::Did(service.name.clone());
                Source::EcuService {
                    // The format declares no targets yet (ADR-336 item 7, ADR-410).
                    target: 0,
                    service_id: self.service_ids[service],
                    field_id: self.field_ids[self.fields_by_name[&(&did, field.as_str())]]
                        .expect("a source field is not a constant"),
                }
            }
        };
        let mut identity = IdentitySources::default();
        for &i in &rows.identity {
            let row = &tables.identity[i];
            let slot = match row.kind {
                IdentityKind::Vin => &mut identity.vin,
                IdentityKind::HardwarePartNumber => &mut identity.hardware_part_number,
                IdentityKind::SoftwareVersion => &mut identity.software_version,
            };
            *slot = Some(source(&rows::SourceRef::Service {
                service: row.service.clone(),
                field: row.field.clone(),
            }));
        }
        let mut preconditions = Preconditions::default();
        for &i in &rows.preconditions {
            let row = &tables.preconditions[i];
            let default = source(&row.default_source);
            let slot = match row.kind {
                PreconditionKind::Voltage => &mut preconditions.voltage_mv,
                PreconditionKind::ExternalSupply => &mut preconditions.external_supply,
                PreconditionKind::Ignition => &mut preconditions.ignition,
                PreconditionKind::Engine => &mut preconditions.engine,
                PreconditionKind::VehicleSpeed => &mut preconditions.vehicle_speed,
            };
            *slot = Some(Precondition {
                satisfied: Satisfied {
                    lower: row.lower,
                    upper: row.upper,
                },
                default_session: Some(default),
                // The programming-session source defaults to the default one (4.14).
                programming_session: Some(row.programming_source.as_ref().map_or(default, source)),
            });
        }
        (identity, preconditions)
    }

    /// The services of `variant`, as the tables define or generate them: its `services.csv`
    /// rows, then the DID, the routine and the IO control services, in row order.
    fn specs(&self, variant: usize) -> Vec<ServiceSpec<'a>> {
        let tables = &self.definition.tables;
        let rows = &self.definition.variants[variant];
        let mut specs = Vec::new();
        for &i in &rows.services {
            let s = &tables.services[i];
            let name = ServiceName {
                name: s.name.clone(),
                generated: None,
            };
            specs.push(ServiceSpec {
                id: self.service_ids[&name],
                name,
                shift: 0,
                mask_of: None,
                control_time_limit: 0,
                settling_nrcs: &[],
                sid: s.sid,
                session: s.session,
                security: s.security,
                timing: &s.timing,
                generated_prefix: Vec::new(),
                request: Some(rows::Container::Request(s.name.clone())),
                response: Some(rows::Container::Response(s.name.clone())),
            });
        }
        for &i in &rows.dids {
            let d = &tables.dids[i];
            let record = || Some(rows::Container::Did(d.name.clone()));
            let did = d.did.to_be_bytes().to_vec();
            let generated = |generated| ServiceName {
                name: d.name.clone(),
                generated: Some(generated),
            };
            if d.read {
                specs.push(ServiceSpec {
                    id: self.service_ids[&generated(Generated::Read)],
                    name: generated(Generated::Read),
                    shift: 0,
                    mask_of: None,
                    control_time_limit: 0,
                    settling_nrcs: &[],
                    sid: 0x22,
                    session: d.read_session,
                    security: d.read_security,
                    timing: &d.timing,
                    generated_prefix: did.clone(),
                    request: None,
                    response: record(),
                });
            }
            if d.write {
                specs.push(ServiceSpec {
                    id: self.service_ids[&generated(Generated::Write)],
                    name: generated(Generated::Write),
                    shift: 0,
                    mask_of: None,
                    control_time_limit: 0,
                    settling_nrcs: &[],
                    sid: 0x2E,
                    session: d.write_session,
                    security: d.write_security,
                    timing: &d.timing,
                    generated_prefix: did,
                    request: record(),
                    response: None,
                });
            }
        }
        for &i in &rows.routines {
            let r = &tables.routines[i];
            for (on, part, generated, sub) in [
                (r.start, RoutinePart::Start, Generated::Start, 0x01),
                (r.stop, RoutinePart::Stop, Generated::Stop, 0x02),
                (r.results, RoutinePart::Results, Generated::Results, 0x03),
            ] {
                if !on {
                    continue;
                }
                let container = |response| {
                    Some(rows::Container::Routine {
                        routine: r.name.clone(),
                        part,
                        response,
                    })
                };
                let [rid_high, rid_low] = r.rid.to_be_bytes();
                let name = ServiceName {
                    name: r.name.clone(),
                    generated: Some(generated),
                };
                specs.push(ServiceSpec {
                    id: self.service_ids[&name],
                    name,
                    shift: 0,
                    mask_of: None,
                    control_time_limit: 0,
                    settling_nrcs: if part == RoutinePart::Stop {
                        &r.stopped_nrcs
                    } else {
                        &[]
                    },
                    sid: 0x31,
                    session: r.session,
                    security: r.security,
                    timing: &r.timing,
                    generated_prefix: vec![sub, rid_high, rid_low],
                    request: container(false),
                    response: container(true),
                });
            }
        }
        for &i in &rows.io_controls {
            self.io_control_specs(i, &mut specs);
        }
        specs
    }

    /// The services of `io_controls.csv` row `row` (4.16). Each takes the DID's identifier and
    /// its control parameter as constants and answers with the DID's record; only `adjust`
    /// sends the record.
    fn io_control_specs(&self, row: usize, specs: &mut Vec<ServiceSpec<'a>>) {
        let definition: &'a Definition = self.definition;
        let tables = &definition.tables;
        let item = &tables.io_controls[row];
        let did = tables
            .dids
            .iter()
            .find(|d| d.name == item.did)
            .expect("resolving checks that an IO control item's DID exists");
        for (control, id) in IoControl::ALL.into_iter().zip(self.io_service_ids[row]) {
            let Some(id) = id else { continue };
            let record = || Some(rows::Container::Did(did.name.clone()));
            let mut prefix = did.did.to_be_bytes().to_vec();
            prefix.push(control.parameter());
            let takes_control = control != IoControl::ReturnControl;
            specs.push(ServiceSpec {
                id,
                name: ServiceName {
                    name: did.name.clone(),
                    generated: Some(Generated::IoControl(control)),
                },
                sid: 0x2F,
                session: item.session,
                security: item.security,
                timing: &item.timing,
                generated_prefix: prefix,
                request: (control == IoControl::Adjust).then(record).flatten(),
                response: record(),
                shift: 1,
                mask_of: Some(row),
                control_time_limit: if takes_control { item.time_limit_ms } else { 0 },
                settling_nrcs: if takes_control {
                    &[]
                } else {
                    &item.released_nrcs
                },
            });
        }
    }

    pub(super) fn variant(&self, variant: usize) -> VariantPart {
        let tables = &self.definition.tables;
        let rows = &self.definition.variants[variant];
        let specs = self.specs(variant);
        // The variant's NRC rows, by the service they name and variant-wide, in row order.
        let mut nrcs = Nrcs::default();
        for &i in &rows.nrcs {
            match &tables.nrcs[i].service {
                Some(service) => nrcs.own.entry(service).or_default().push(i),
                None => nrcs.wide.push(i),
            }
        }
        let services = specs.iter().map(|spec| self.service(spec, &nrcs)).collect();
        let layouts = self.layouts(
            specs
                .iter()
                .flat_map(|spec| [spec.request.as_ref(), spec.response.as_ref()])
                .flatten(),
        );
        let name = &tables.variants[variant].name;
        let patterns = tables
            .variant_patterns
            .iter()
            .filter(|p| &p.variant == name)
            .map(|p| {
                let response = response_container(&p.service)
                    .expect("a variant pattern names a service whose response has fields");
                let mut pattern = VariantPatternT::default();
                pattern.service_id = self.service_ids[&p.service];
                pattern.field_id = self.field_id(&response, &p.field);
                pattern.pattern = p.pattern;
                let field = &tables.fields[self.fields_by_name[&(&response, p.field.as_str())]];
                pattern.expected = Some(if field.field_type == Some(FieldType::Bcd) {
                    bcd_number(&p.expected)
                } else {
                    p.expected.clone()
                });
                pattern
            })
            .collect();
        VariantPart {
            services,
            layouts,
            patterns,
        }
    }

    fn service(&self, spec: &ServiceSpec, nrcs: &Nrcs) -> ServiceT {
        let part = |container: Option<&rows::Container>| {
            let mut prefix = spec.generated_prefix.clone();
            let mut fields = Vec::new();
            for &i in container
                .and_then(|c| self.fields_by_container.get(c))
                .into_iter()
                .flatten()
            {
                let f = &self.definition.tables.fields[i];
                match f.constant.as_deref() {
                    Some(value) => {
                        prefix.extend(constant_bytes(f, value).expect("a valid constant"));
                    }
                    None => fields.push(self.field(i, spec.shift)),
                }
            }
            (prefix, fields)
        };
        let tables = &self.definition.tables;
        let (request_prefix, mut params) = part(spec.request.as_ref());
        params.extend(spec.mask_of.and_then(|row| self.masks[row].clone()));
        let (response_prefix, fields) = part(spec.response.as_ref());
        let mut request = RequestT::default();
        request.sid = spec.sid;
        request.prefix = Some(request_prefix);
        request.params = Some(params);
        let mut positive = PositiveResponseT::default();
        positive.sid = spec.sid + 0x40;
        positive.prefix = Some(response_prefix);
        positive.fields = Some(fields);
        // The service's own rows, then the variant-wide rows whose NRC none of them replaces
        // (4.9). A variant holds each NRC once variant-wide, so the second list is short.
        let own = nrcs.own.get(&spec.name).map_or(&[][..], Vec::as_slice);
        let replaced: HashSet<u8> = own.iter().map(|&i| tables.nrcs[i].nrc).collect();
        let wide = nrcs
            .wide
            .iter()
            .filter(|&&i| !replaced.contains(&tables.nrcs[i].nrc));
        let negatives = own
            .iter()
            .chain(wide)
            .map(|&i| {
                let row = &tables.nrcs[i];
                let mut negative = NegativeResponseT::default();
                negative.nrc = row.nrc;
                negative.message_id = self.text_id(row.text.as_deref());
                negative.retryable = row.retryable;
                negative
            })
            .collect();
        let mut service = ServiceT::default();
        service.id = spec.id;
        service.short_name = Some(short_name(&spec.name));
        service.request = Some(Box::new(request));
        service.positive = Some(Box::new(positive));
        service.negatives = Some(negatives);
        service.required_session = spec.session;
        service.required_security_level = spec.security;
        service.p2_millis = spec.timing.p2_ms;
        service.p2_star_millis = spec.timing.p2_star_ms;
        service.control_time_limit_millis = spec.control_time_limit;
        service.settling_nrcs =
            (!spec.settling_nrcs.is_empty()).then(|| spec.settling_nrcs.to_vec());
        service
    }

    /// The IR field of `fields.csv` row `row`, which is not a constant, in a message that has
    /// `shift` more bytes before its container's position 0 than 5.2 counts.
    fn field(&self, row: usize, shift: u32) -> FieldT {
        let f = &self.definition.tables.fields[row];
        let mut field = FieldT::default();
        field.id = self.field_ids[row].expect("a constant is not an IR field");
        field.short_name = Some(f.name.clone());
        match f.byte {
            Some(byte) => {
                // Bytes before the container's position 0 (5.2).
                let base: u64 = match f.container {
                    rows::Container::Request(_) | rows::Container::Response(_) => 1,
                    rows::Container::Did(_) => 3,
                    rows::Container::Routine { .. } => 4,
                    rows::Container::Layout(_) => 0,
                };
                let offset = (base + u64::from(shift) + u64::from(byte)) * 8 + u64::from(f.bit);
                field.placement = Placement::Absolute;
                field.bit_offset =
                    u32::try_from(offset).expect("bit offsets beyond 32 bits are rejected");
            }
            None => {
                field.placement = Placement::AfterPrevious;
                field.bit_offset = f.bit.into();
            }
        }
        if let Some(shape) = f.shape {
            field.shape = self.shape(f, shape);
            return field;
        }
        let length = f.length.unwrap_or(Length::Fixed);
        field.length_kind = match length {
            Length::Fixed => LengthKind::Fixed,
            Length::Field => LengthKind::FromField,
            Length::Leading => LengthKind::LeadingLength,
            Length::Terminated => LengthKind::Terminated,
        };
        if matches!(length, Length::Fixed | Length::Leading) {
            field.bit_length = f.bits.expect("a fixed or leading field has a width");
        }
        field.kind = match f.field_type.expect("a scalar field has a type") {
            FieldType::Uint => DataKind::Uint,
            FieldType::Int => DataKind::Int,
            FieldType::Float => DataKind::Float,
            FieldType::Ascii => DataKind::Ascii,
            FieldType::Bytes => DataKind::Bytes,
            FieldType::Bcd => DataKind::Bcd,
            FieldType::Utf8 => DataKind::Utf8,
            FieldType::Unicode2 => DataKind::Unicode2,
        };
        field.byte_order = if f.big_endian {
            ByteOrder::Big
        } else {
            ByteOrder::Little
        };
        field.compu = match &f.conversion {
            Some(name) => self.compus[name.as_str()].clone(),
            None => identity(),
        };
        field.unit_id = f.unit.as_deref().map_or(0, |key| self.unit_ids[key]);
        if length == Length::Field {
            field.length_field_id = self.reference_id(f);
        }
        if length == Length::Terminated {
            field.min_bytes = f.min_bytes.unwrap_or(0);
            field.max_bytes = f.max_bytes.unwrap_or(0);
            field.termination = match f.terminator.unwrap_or(Terminator::End) {
                Terminator::End => Termination::EndOfPdu,
                Terminator::Zero => Termination::Zero,
                Terminator::Ff => Termination::HexFF,
            };
        }
        field
    }

    fn shape(&self, f: &FieldRow, shape: rows::Shape) -> ShapeT {
        let layout_id = |name: Option<&String>| name.map_or(0, |n| self.layout_ids[n.as_str()]);
        let key = (&f.container, f.name.as_str());
        match shape {
            rows::Shape::Group => {
                let mut group = GroupT::default();
                group.layout_id = layout_id(f.layout.as_ref());
                ShapeT::Group(Box::new(group))
            }
            rows::Shape::Repeat => {
                let (row, marker_id) = self.repeats[&key];
                let mut repeat = RepeatT::default();
                repeat.layout_id = layout_id(f.layout.as_ref());
                match self.definition.tables.repeats[row].count {
                    rows::RepeatCount::Fixed { items, item_bytes } => {
                        repeat.count = RepeatCount::Fixed;
                        repeat.fixed_count = items;
                        repeat.item_byte_size = item_bytes;
                    }
                    rows::RepeatCount::Field => {
                        repeat.count = RepeatCount::FromField;
                        repeat.count_field_id = self.reference_id(f);
                    }
                    rows::RepeatCount::Marker { bits, lower, upper } => {
                        let mut marker = FieldT::default();
                        marker.id = marker_id;
                        marker.short_name = Some(format!("{}.marker", f.name));
                        marker.placement = Placement::Absolute;
                        marker.length_kind = LengthKind::Fixed;
                        marker.bit_length = bits.into();
                        marker.kind = DataKind::Uint;
                        marker.compu = identity();
                        repeat.count = RepeatCount::UntilMarker;
                        repeat.marker = Some(Box::new(marker));
                        // Stored bit for bit in int64 (5.4).
                        repeat.marker_lower = lower.cast_signed();
                        repeat.marker_upper = upper.cast_signed();
                    }
                    rows::RepeatCount::End => repeat.count = RepeatCount::UntilEndOfPdu,
                }
                ShapeT::Repeat(Box::new(repeat))
            }
            rows::Shape::Select => {
                let mut select = SelectT::default();
                select.key_field_id = self.reference_id(f);
                let mut cases = Vec::new();
                for &i in self.cases.get(&key).into_iter().flatten() {
                    let row = &self.definition.tables.select_cases[i];
                    match row.range {
                        None => {
                            select.has_default = true;
                            select.default_layout_id = layout_id(row.layout.as_ref());
                        }
                        Some((lower, upper)) => {
                            let mut case = SelectCaseT::default();
                            case.short_name = Some(row.case.clone());
                            case.lower = int64_bits(lower);
                            case.upper = int64_bits(upper);
                            case.layout_id = layout_id(row.layout.as_ref());
                            cases.push(case);
                        }
                    }
                }
                select.cases = Some(cases);
                ShapeT::Select(Box::new(select))
            }
        }
    }

    /// The layouts the fields of `containers` reach through `group`, `repeat` and `select`
    /// fields, directly or through other layouts, sorted by id (4.10).
    fn layouts<'c>(&self, containers: impl Iterator<Item = &'c rows::Container>) -> Vec<LayoutT> {
        let tables = &self.definition.tables;
        let mut reached: BTreeMap<u32, &str> = BTreeMap::new();
        let mut pending: Vec<rows::Container> = containers.cloned().collect();
        while let Some(container) = pending.pop() {
            for &i in self
                .fields_by_container
                .get(&container)
                .into_iter()
                .flatten()
            {
                let f = &tables.fields[i];
                let Some(shape) = f.shape else { continue };
                let targets: Vec<&str> = match shape {
                    rows::Shape::Group | rows::Shape::Repeat => {
                        f.layout.as_deref().into_iter().collect()
                    }
                    rows::Shape::Select => self
                        .cases
                        .get(&(&f.container, f.name.as_str()))
                        .into_iter()
                        .flatten()
                        .filter_map(|&c| tables.select_cases[c].layout.as_deref())
                        .collect(),
                };
                for name in targets {
                    if reached.insert(self.layout_ids[name], name).is_none() {
                        pending.push(rows::Container::Layout(name.to_owned()));
                    }
                }
            }
        }
        reached
            .into_iter()
            .map(|(id, name)| {
                let row = &tables.layouts[id as usize - 1];
                let container = rows::Container::Layout(name.to_owned());
                let mut layout = LayoutT::default();
                layout.id = id;
                layout.short_name = Some(name.to_owned());
                layout.byte_size = row.byte_size;
                layout.fields = Some(self.layout_fields(&container));
                layout
            })
            .collect()
    }

    /// The IR fields of the layout container `container`, in row order, with their own ids. A
    /// layout holds no constant (5.3).
    pub(super) fn layout_fields(&self, container: &rows::Container) -> Vec<FieldT> {
        self.fields_by_container
            .get(container)
            .into_iter()
            .flatten()
            .map(|&i| self.field(i, 0))
            .collect()
    }

    /// The id of the field `f`'s `ref` names, in `f`'s container (5.2).
    fn reference_id(&self, f: &FieldRow) -> u32 {
        let name = f.reference.as_deref().expect("the field has a ref");
        self.field_id(&f.container, name)
    }

    fn field_id(&self, container: &rows::Container, name: &str) -> u32 {
        self.field_ids[self.fields_by_name[&(container, name)]].expect("refers to an IR field")
    }

    pub(super) fn text_id(&self, key: Option<&str>) -> u32 {
        key.map_or(0, |key| self.text_ids[key])
    }
}

/// A select-case limit as the int64 the IR stores (5.4): a limit of 2^63 or more is kept bit for
/// bit. The table reader bounds a limit to -2^63 through 2^64 - 1, so one of those two
/// conversions holds.
pub(super) fn int64_bits(limit: i128) -> i64 {
    i64::try_from(limit).unwrap_or_else(|_| {
        u64::try_from(limit)
            .expect("a select case limit is read within -2^63 to 2^64 - 1")
            .cast_signed()
    })
}

/// The number that BCD digits spell, as the big-endian bytes a pattern compares it with
/// (ADR-306), in eight bytes: the digits `12 34` become 1234, `00 00 00 00 00 00 04 D2`. The
/// table check has kept the digits to at most eight bytes, which spell less than 2^64, and each
/// digit to 0 to 9.
fn bcd_number(digits: &[u8]) -> Vec<u8> {
    let number = digits.iter().fold(0u64, |n, &b| {
        n * 100 + u64::from(b >> 4) * 10 + u64::from(b & 0x0F)
    });
    number.to_be_bytes().to_vec()
}

/// The container of the fields of a service's positive response, if it can have any.
fn response_container(service: &ServiceName) -> Option<rows::Container> {
    let routine = |part| rows::Container::Routine {
        routine: service.name.clone(),
        part,
        response: true,
    };
    match service.generated {
        None => Some(rows::Container::Response(service.name.clone())),
        Some(Generated::Read) => Some(rows::Container::Did(service.name.clone())),
        Some(Generated::Write) => None,
        // No table names an IO control service (`tables::values::service_name`).
        Some(Generated::IoControl(_)) => Some(rows::Container::Did(service.name.clone())),
        Some(Generated::Start) => Some(routine(RoutinePart::Start)),
        Some(Generated::Stop) => Some(routine(RoutinePart::Stop)),
        Some(Generated::Results) => Some(routine(RoutinePart::Results)),
    }
}

/// `Service.short_name`: the name, with a generated service's suffix (4.7, 4.8).
fn short_name(service: &ServiceName) -> String {
    match service.generated {
        None => service.name.clone(),
        Some(generated) => format!("{}.{}", service.name, generated.suffix()),
    }
}

/// The controlEnableMaskRecord of a record of `parameters` fields, 2 to 64 (4.16): whole
/// bytes, one bit per field, the first field at the most significant bit (ISO 14229-1 (2026)
/// 12.2.2.3).
fn enable_mask(id: u32, parameters: usize) -> FieldT {
    let bits = parameters.div_ceil(8) * 8;
    let mut field = FieldT::default();
    field.id = id;
    field.short_name = Some("mask".to_owned());
    field.placement = Placement::AfterPrevious;
    field.length_kind = LengthKind::Fixed;
    field.bit_length = u32::try_from(bits).expect("a record has at most 64 fields");
    field.kind = DataKind::Uint;
    field.byte_order = ByteOrder::Big;
    field.compu = identity();
    field
}

fn identity() -> CompuT {
    CompuT::CompuIdentity(Box::default())
}

/// The `Compu` of a conversion, with its `conversion_scales.csv` rows in row order (4.5).
fn compu(
    row: &ConversionRow,
    scale_rows: &[&rows::ConversionScaleRow],
    text_ids: &HashMap<&str, u32>,
) -> CompuT {
    let scales = || scale_rows.iter().copied();
    let limits = |s: &rows::ConversionScaleRow, parse: &dyn Fn(&str) -> f64| {
        let lower = parse(s.lower.as_deref().expect("a scale row has a lower limit"));
        let upper = s.upper.as_deref().map_or(lower, parse);
        (lower, upper)
    };
    match &row.kind {
        ConversionKind::Identity => identity(),
        ConversionKind::Linear {
            numerator,
            denominator,
            offset,
        } => {
            let mut linear = CompuLinearT::default();
            linear.numerator = *numerator;
            linear.denominator = *denominator;
            linear.offset = *offset;
            CompuT::CompuLinear(Box::new(linear))
        }
        ConversionKind::ScaleLinear => {
            let float = |c: &str| values::float(c).expect("a valid limit");
            let mut scale_linear = CompuScaleLinearT::default();
            scale_linear.scales = Some(
                scales()
                    .map(|s| {
                        let (lower, upper) = limits(s, &float);
                        LinearScaleT {
                            lower,
                            upper,
                            numerator: s.numerator.unwrap_or(1.0),
                            denominator: s.denominator.unwrap_or(1.0),
                            offset: s.offset.unwrap_or(0.0),
                        }
                    })
                    .collect(),
            );
            CompuT::CompuScaleLinear(Box::new(scale_linear))
        }
        ConversionKind::TextTable { default_text } => {
            let integer = |c: &str| -> i64 {
                let v = values::integer(c, true, i64::MIN.into(), i64::MAX.into())
                    .expect("a valid limit");
                i64::try_from(v).expect("checked to fit")
            };
            let mut table = CompuTextTableT::default();
            table.entries = Some(
                scales()
                    .map(|s| {
                        let lower = integer(s.lower.as_deref().expect("a lower limit"));
                        let upper = s.upper.as_deref().map_or(lower, integer);
                        let mut entry = TextEntryT::default();
                        entry.lower = lower;
                        entry.upper = upper;
                        entry.text_id = text_ids[s.text.as_deref().expect("a text")];
                        entry
                    })
                    .collect(),
            );
            table.default_text_id = default_text.as_deref().map_or(0, |key| text_ids[key]);
            CompuT::CompuTextTable(Box::new(table))
        }
        ConversionKind::Interpolation => {
            let mut interp = CompuTableInterpT::default();
            interp.points = Some(
                scales()
                    .map(|s| InterpPointT {
                        internal: s.internal.expect("an internal value"),
                        physical: s.physical.expect("a physical value"),
                    })
                    .collect(),
            );
            CompuT::CompuTableInterp(Box::new(interp))
        }
        ConversionKind::Rational {
            numerator_coeffs,
            denominator_coeffs,
        } => {
            let mut rational = CompuRationalT::default();
            rational.numerator_coeffs = Some(numerator_coeffs.clone());
            rational.denominator_coeffs = Some(denominator_coeffs.clone());
            CompuT::CompuRational(Box::new(rational))
        }
    }
}
