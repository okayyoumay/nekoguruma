//! Resolving the typed rows of a definition into a [`Definition`]: references between tables,
//! variant scoping, and the rules of `docs/csv-tables.md` sections 3 and 4 that compare rows.
//! [`resolve`] then runs the rules of fields and nested layouts (`fields.rs`) as the next stage
//! (ADR-298).

use std::collections::{BTreeSet, HashMap, HashSet};

use super::Tables;
use super::error::{ErrorCode, Errors, Rejected};
use super::rows::*;
use super::values::{self, Generated, ServiceName};

/// The rows of each scoped table that one variant's document contains, as indices into the
/// tables of [`Definition::tables`], in row order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VariantRows {
    pub protocols: Vec<usize>,
    pub comparams: Vec<usize>,
    pub services: Vec<usize>,
    pub dids: Vec<usize>,
    pub routines: Vec<usize>,
    pub io_controls: Vec<usize>,
    pub nrcs: Vec<usize>,
    pub dtcs: Vec<usize>,
    pub flash_sessions: Vec<usize>,
    pub identity: Vec<usize>,
    pub preconditions: Vec<usize>,
}

/// A definition whose references resolve and whose scoped rows are assigned to variants.
#[derive(Debug, Clone, PartialEq)]
pub struct Definition {
    /// The typed rows, as read.
    pub tables: Tables,
    /// For each row of `variants.csv`, in its order, the scoped rows its document contains.
    pub variants: Vec<VariantRows>,
}

impl Definition {
    /// The `nrcs.csv` rows that give `service`'s negative responses in the document of variant
    /// `variant` (an index into `variants.csv`), in order (4.9): the rows naming the service,
    /// then the variant-wide rows whose NRC none of those rows replaces.
    pub fn negative_responses(&self, variant: usize, service: &ServiceName) -> Vec<usize> {
        let rows = &self.variants[variant].nrcs;
        let nrcs = &self.tables.nrcs;
        let own: Vec<usize> = rows
            .iter()
            .copied()
            .filter(|&i| nrcs[i].service.as_ref() == Some(service))
            .collect();
        let wide = rows.iter().copied().filter(|&i| {
            nrcs[i].service.is_none() && !own.iter().any(|&o| nrcs[o].nrc == nrcs[i].nrc)
        });
        own.iter().copied().chain(wide).collect()
    }
}

/// Resolves `tables`, then checks the rules of fields and nested layouts (ADR-298); every error
/// of the stage that fails is reported.
pub fn resolve(tables: Tables) -> Result<Definition, Rejected> {
    let mut errors = Errors::default();
    let variants = Resolver::new(&tables, &mut errors).run();
    if !errors.0.is_empty() {
        return Err(Rejected::new(errors.0));
    }
    // The field rules need resolved references, so they form the next stage.
    let definition = Definition { tables, variants };
    super::fields::check(&definition, &mut errors);
    // The fields a source names are judged once the field rules hold for all fields.
    if errors.0.is_empty() {
        super::restart::check(&definition, &mut errors);
    }
    if errors.0.is_empty() {
        Ok(definition)
    } else {
        Err(Rejected::new(errors.0))
    }
}

/// The set of variants (indices into `variants.csv`) a row belongs to.
type Variants = BTreeSet<usize>;

/// Where a service's positive response fields are.
#[derive(Clone)]
struct ServiceInfo {
    variants: Variants,
    /// The positive response's container; `None` when it holds only generated constants.
    response: Option<Container>,
    /// The row's `variants` list named an unknown variant, so `variants` may lack some.
    partial: bool,
}

struct Resolver<'a> {
    t: &'a Tables,
    e: &'a mut Errors,
    variant_index: HashMap<&'a str, usize>,
    all: Variants,
    /// The rows, as (file, line), whose `variants` list named an unknown variant. A check that
    /// would fail only because such a row lacks a variant is skipped, since the row's own error
    /// already explains it (section 7).
    partial: HashSet<(&'static str, Line)>,
}

impl<'a> Resolver<'a> {
    fn new(t: &'a Tables, e: &'a mut Errors) -> Self {
        let variant_index = t
            .variants
            .iter()
            .enumerate()
            .map(|(i, v)| (v.name.as_str(), i))
            .collect();
        let all = (0..t.variants.len()).collect();
        Self {
            t,
            e,
            variant_index,
            all,
            partial: HashSet::new(),
        }
    }

    fn error(&mut self, code: ErrorCode, file: &str, line: Line, column: &str, hint: String) {
        self.e.push(code, file, Some(line), Some(column), hint);
    }

    fn unknown(&mut self, file: &str, line: Line, column: &str, hint: String) {
        self.error(ErrorCode::UnknownReference, file, line, column, hint);
    }

    /// The variants of a scoped row: its `variants` list, or every variant when empty. Unknown
    /// names are reported and left out.
    fn scope(&mut self, file: &'static str, line: Line, scope: &Scope) -> Variants {
        if scope.is_empty() {
            return self.all.clone();
        }
        let mut variants = Variants::new();
        for name in scope {
            match self.variant_named(file, line, "variants", name) {
                Some(i) => {
                    variants.insert(i);
                }
                None => {
                    self.partial.insert((file, line));
                }
            }
        }
        variants
    }

    /// The index in `variants.csv` of the variant a cell names; an unknown name is reported.
    fn variant_named(&mut self, file: &str, line: Line, column: &str, name: &str) -> Option<usize> {
        let variant = self.variant_index.get(name).copied();
        if variant.is_none() {
            self.unknown(
                file,
                line,
                column,
                format!("no variant named {name} in variants.csv"),
            );
        }
        variant
    }

    /// A variant attribute names its variant, and its label and value are texts (4.17).
    fn variant_attributes(&mut self, texts: &HashSet<String>) {
        let t = self.t;
        for row in &t.variant_attributes {
            let file = "variant_attributes.csv";
            self.variant_named(file, row.line, "variant", &row.variant);
            self.text(file, row.line, "label", Some(&row.label), texts);
            self.text(file, row.line, "value", Some(&row.value), texts);
        }
    }

    fn run(mut self) -> Vec<VariantRows> {
        let t = self.t;
        let protocols: Vec<Variants> = t
            .protocols
            .iter()
            .map(|r| self.scope("protocols.csv", r.line, &r.variants))
            .collect();
        let comparams: Vec<Variants> = t
            .comparams
            .iter()
            .map(|r| self.scope("comparams.csv", r.line, &r.variants))
            .collect();
        let services: Vec<Variants> = t
            .services
            .iter()
            .map(|r| self.scope("services.csv", r.line, &r.variants))
            .collect();
        let dids: Vec<Variants> = t
            .dids
            .iter()
            .map(|r| self.scope("dids.csv", r.line, &r.variants))
            .collect();
        let routines: Vec<Variants> = t
            .routines
            .iter()
            .map(|r| self.scope("routines.csv", r.line, &r.variants))
            .collect();
        let io_controls: Vec<Variants> = t
            .io_controls
            .iter()
            .map(|r| self.scope("io_controls.csv", r.line, &r.variants))
            .collect();
        let nrcs: Vec<Variants> = t
            .nrcs
            .iter()
            .map(|r| self.scope("nrcs.csv", r.line, &r.variants))
            .collect();
        let dtcs: Vec<Variants> = t
            .dtcs
            .iter()
            .map(|r| self.scope("dtcs.csv", r.line, &r.variants))
            .collect();
        let flash_sessions: Vec<Variants> = t
            .flash_sessions
            .iter()
            .map(|r| self.scope("flash_sessions.csv", r.line, &r.variants))
            .collect();
        let identity: Vec<Variants> = t
            .identity
            .iter()
            .map(|r| self.scope("identity.csv", r.line, &r.variants))
            .collect();
        let preconditions: Vec<Variants> = t
            .preconditions
            .iter()
            .map(|r| self.scope("preconditions.csv", r.line, &r.variants))
            .collect();

        let catalog = |rows: &[CatalogRow]| -> HashSet<String> {
            rows.iter().map(|r| r.key.clone()).collect()
        };
        let texts = catalog(&t.texts);
        let units = catalog(&t.units);
        let layouts: HashSet<&str> = t.layouts.iter().map(|r| r.name.as_str()).collect();
        let conversions: HashMap<&str, &ConversionRow> =
            t.conversions.iter().map(|r| (r.name.as_str(), r)).collect();
        let service_map = self.services(&services, &dids, &routines);

        self.protocols_per_variant(&protocols);
        self.application_layers();
        self.comparams(&comparams, &protocols);
        self.variant_patterns(&service_map, &conversions);
        self.variant_attributes(&texts);
        self.nrcs(&nrcs, &service_map, &texts);
        self.conversions(&texts);
        self.conversion_scales(&conversions, &texts);
        self.dtcs(&dtcs, &layouts, &texts);
        self.flash(&flash_sessions);
        self.restart_sources(&identity, &preconditions, &service_map);
        self.io_control_dids(&io_controls, &dids);
        self.fields(&conversions, &units, &layouts);
        self.nested(&layouts);
        self.per_variant_duplicates(
            &protocols,
            &dids,
            &routines,
            &io_controls,
            &nrcs,
            &dtcs,
            &flash_sessions,
            &identity,
            &preconditions,
        );
        // Last: the rules of the declared link judge rows whose references the stages above
        // have resolved (ADR-406).
        self.declared_links(&protocols, &comparams);

        let members = |sets: &[Variants], v: usize| -> Vec<usize> {
            sets.iter()
                .enumerate()
                .filter(|(_, s)| s.contains(&v))
                .map(|(i, _)| i)
                .collect()
        };
        (0..t.variants.len())
            .map(|v| VariantRows {
                protocols: members(&protocols, v),
                comparams: members(&comparams, v),
                services: members(&services, v),
                dids: members(&dids, v),
                routines: members(&routines, v),
                io_controls: members(&io_controls, v),
                nrcs: members(&nrcs, v),
                dtcs: members(&dtcs, v),
                flash_sessions: members(&flash_sessions, v),
                identity: members(&identity, v),
                preconditions: members(&preconditions, v),
            })
            .collect()
    }

    /// Every service a service name can mean, declared or generated (4.6 to 4.8).
    fn services(
        &mut self,
        services: &[Variants],
        dids: &[Variants],
        routines: &[Variants],
    ) -> HashMap<ServiceName, ServiceInfo> {
        let t = self.t;
        let mut map = HashMap::new();
        for (row, variants) in t.services.iter().zip(services) {
            map.insert(
                ServiceName {
                    name: row.name.clone(),
                    generated: None,
                },
                ServiceInfo {
                    variants: variants.clone(),
                    response: Some(Container::Response(row.name.clone())),
                    partial: self.partial.contains(&("services.csv", row.line)),
                },
            );
        }
        for (row, variants) in t.dids.iter().zip(dids) {
            for (on, generated) in [(row.read, Generated::Read), (row.write, Generated::Write)] {
                if on {
                    map.insert(
                        ServiceName {
                            name: row.name.clone(),
                            generated: Some(generated),
                        },
                        ServiceInfo {
                            variants: variants.clone(),
                            // A write's positive response echoes only the identifier (4.7).
                            response: (generated == Generated::Read)
                                .then(|| Container::Did(row.name.clone())),
                            partial: self.partial.contains(&("dids.csv", row.line)),
                        },
                    );
                }
            }
        }
        for (row, variants) in t.routines.iter().zip(routines) {
            for (on, generated, part) in [
                (row.start, Generated::Start, RoutinePart::Start),
                (row.stop, Generated::Stop, RoutinePart::Stop),
                (row.results, Generated::Results, RoutinePart::Results),
            ] {
                if on {
                    map.insert(
                        ServiceName {
                            name: row.name.clone(),
                            generated: Some(generated),
                        },
                        ServiceInfo {
                            variants: variants.clone(),
                            response: Some(Container::Routine {
                                routine: row.name.clone(),
                                part,
                                response: true,
                            }),
                            partial: self.partial.contains(&("routines.csv", row.line)),
                        },
                    );
                }
            }
        }
        map
    }

    /// An IO control item names a DID that each of its variants' documents has (4.16).
    fn io_control_dids(&mut self, io_controls: &[Variants], dids: &[Variants]) {
        let t = self.t;
        for (row, variants) in t.io_controls.iter().zip(io_controls) {
            // A DID name is unique in the table.
            let Some((did, did_variants)) =
                t.dids.iter().zip(dids).find(|(did, _)| did.name == row.did)
            else {
                self.unknown(
                    "io_controls.csv",
                    row.line,
                    "did",
                    format!("no DID {} in dids.csv", row.did),
                );
                continue;
            };
            let missing: Vec<&str> = variants
                .difference(did_variants)
                .map(|&v| t.variants[v].name.as_str())
                .collect();
            if !missing.is_empty() && !self.partial.contains(&("dids.csv", did.line)) {
                self.unknown(
                    "io_controls.csv",
                    row.line,
                    "did",
                    format!(
                        "DID {} is not in the document of {}",
                        row.did,
                        missing.join(", ")
                    ),
                );
            }
        }
    }

    /// Every variant needs a protocol (4.3).
    fn protocols_per_variant(&mut self, protocols: &[Variants]) {
        // A protocol whose scope names an unknown variant may have been meant for any of them.
        if self
            .t
            .protocols
            .iter()
            .any(|p| self.partial.contains(&("protocols.csv", p.line)))
        {
            return;
        }
        for (i, variant) in self.t.variants.iter().enumerate() {
            if !protocols.iter().any(|p| p.contains(&i)) {
                self.error(
                    ErrorCode::MissingColumn,
                    "variants.csv",
                    variant.line,
                    "name",
                    format!("variant {} has no protocol in protocols.csv", variant.name),
                );
            }
        }
    }

    /// A protocol names an application layer a profile ships for (4.3, ADR-309 item 3). A
    /// variant declares one protocol ([`Resolver::declared_links`]), so it has one layer.
    fn application_layers(&mut self) {
        for row in &self.t.protocols {
            if crate::profile::get(&row.application_layer).is_none() {
                let known: Vec<&str> = crate::profile::ALL.iter().map(|p| p.layer).collect();
                self.error(
                    ErrorCode::UnknownReference,
                    "protocols.csv",
                    row.line,
                    "application_layer",
                    format!(
                        "no profile ships for application layer {:?} (known: {})",
                        row.application_layer,
                        known.join(", ")
                    ),
                );
            }
        }
    }

    /// A ComParam names a protocol in each of its variants' documents (4.3).
    fn comparams(&mut self, comparams: &[Variants], protocols: &[Variants]) {
        let t = self.t;
        for (row, variants) in t.comparams.iter().zip(comparams) {
            let missing: Vec<&str> = variants
                .iter()
                .filter(|&&v| {
                    !t.protocols
                        .iter()
                        .zip(protocols)
                        .any(|(p, pv)| p.name == row.protocol && pv.contains(&v))
                })
                .map(|&v| t.variants[v].name.as_str())
                .collect();
            let partial = t.protocols.iter().any(|p| {
                p.name == row.protocol && self.partial.contains(&("protocols.csv", p.line))
            });
            if !t.protocols.iter().any(|p| p.name == row.protocol) {
                // Reported whatever the row's own scope resolved to.
                self.unknown(
                    "comparams.csv",
                    row.line,
                    "protocol",
                    format!("no protocol {} in protocols.csv", row.protocol),
                );
            } else if !missing.is_empty() && !partial {
                self.unknown(
                    "comparams.csv",
                    row.line,
                    "protocol",
                    format!(
                        "no protocol {} in the document of {}",
                        row.protocol,
                        missing.join(", ")
                    ),
                );
            }
        }
    }

    /// A variant declares one protocol, and the link it declares is one the agent can open: the
    /// rules of `diag_ir::link` the agent applies when a job starts are applied here to each
    /// variant's protocol rows and their ComParams, each refusal at the row and column that
    /// caused it (4.3, ADR-406). A row shared by several variants is reported once per refusal.
    /// A row whose `variants` list names an unknown variant still takes part in the variants it
    /// does name: what is found there holds whichever variant the author meant. A protocol whose
    /// layer no profile ships for is not also judged as not UDS, since `application_layers`
    /// reports it.
    fn declared_links(&mut self, protocols: &[Variants], comparams: &[Variants]) {
        use diag_ir::link::{
            ComParamRefusal, Identifier, LinkRefusal, UDS_LAYER, check_protocol, only_protocol,
        };
        let t = self.t;
        // The refusal's kind keeps two refusals of one cell apart.
        let mut reported: HashSet<(&'static str, Line, &'static str, ErrorCode, &'static str)> =
            HashSet::new();
        let mut found: Vec<(
            ErrorCode,
            &'static str,
            Line,
            &'static str,
            &'static str,
            String,
        )> = Vec::new();
        for (v, variant) in t.variants.iter().enumerate() {
            let rows: Vec<&ProtocolRow> = t
                .protocols
                .iter()
                .zip(protocols)
                .filter(|(_, scope)| scope.contains(&v))
                .map(|(row, _)| row)
                .collect();
            if let Err(LinkRefusal::SeveralProtocols) = only_protocol(&rows) {
                for (at, row) in rows.iter().enumerate().skip(1) {
                    // The same name twice is the duplicate `per_variant_duplicates` reports.
                    if rows[..at].iter().any(|earlier| earlier.name == row.name) {
                        continue;
                    }
                    found.push((
                        ErrorCode::Unsupported,
                        "protocols.csv",
                        row.line,
                        "name",
                        "several",
                        format!(
                            "variant {} already declares protocol {} on line {}; a variant \
                             declares one protocol (ADR-324)",
                            variant.name, rows[0].name, rows[0].line
                        ),
                    ));
                }
            }
            let variant_comparams: Vec<&ComParamRow> = t
                .comparams
                .iter()
                .zip(comparams)
                .filter(|(_, scope)| scope.contains(&v))
                .map(|(row, _)| row)
                .collect();
            for row in rows {
                let (declared, params) = declared_protocol(row, variant_comparams.iter().copied());
                let Err(refusals) = check_protocol(&declared) else {
                    continue;
                };
                let has_profile = crate::profile::get(&row.application_layer).is_some();
                for refusal in refusals {
                    let hint = refusal.to_string();
                    let (code, file, line, column, kind, hint) = match refusal {
                        LinkRefusal::NoProtocol | LinkRefusal::SeveralProtocols => continue,
                        LinkRefusal::NotUdsOnCan { .. } if !has_profile => continue,
                        LinkRefusal::NotUdsOnCan { .. } => {
                            let column = if row.application_layer == UDS_LAYER {
                                "name"
                            } else {
                                "application_layer"
                            };
                            (
                                ErrorCode::Unsupported,
                                "protocols.csv",
                                row.line,
                                column,
                                "not-uds-on-can",
                                hint,
                            )
                        }
                        LinkRefusal::ExtendedAddressing => (
                            ErrorCode::Unsupported,
                            "protocols.csv",
                            row.line,
                            "extended_addressing",
                            "extended",
                            hint,
                        ),
                        LinkRefusal::WideIdentifier { which, .. } => {
                            let column = match which {
                                Identifier::Tx => "tx_id",
                                Identifier::Rx => "rx_id",
                                Identifier::Functional => "functional_id",
                            };
                            (
                                ErrorCode::BadValue,
                                "protocols.csv",
                                row.line,
                                column,
                                "wide",
                                hint,
                            )
                        }
                        LinkRefusal::ZeroBaudRate => (
                            ErrorCode::BadValue,
                            "protocols.csv",
                            row.line,
                            "baud_rate",
                            "baud",
                            hint,
                        ),
                        LinkRefusal::ComParam { at, name, why } => {
                            let line = params[at].line;
                            let (code, column, kind, hint) = match why {
                                ComParamRefusal::DeclaredTwice { earlier } => (
                                    ErrorCode::Duplicate,
                                    "name",
                                    "twice",
                                    format!(
                                        "ComParam {name} of {} is already defined for {} on \
                                         line {} (names compare ignoring case)",
                                        row.name, variant.name, params[earlier].line
                                    ),
                                ),
                                ComParamRefusal::HasUnit => {
                                    (ErrorCode::Unsupported, "name", "unit", hint)
                                }
                                ComParamRefusal::SetByLink => {
                                    (ErrorCode::Unsupported, "name", "set-by-link", hint)
                                }
                                ComParamRefusal::OutlastsHost => {
                                    (ErrorCode::Unsupported, "name", "outlasts", hint)
                                }
                                ComParamRefusal::NotStandardName => {
                                    (ErrorCode::BadValue, "name", "not-standard", hint)
                                }
                                ComParamRefusal::NotUnsigned32(_) => {
                                    (ErrorCode::BadValue, "value", "not-u32", hint)
                                }
                                ComParamRefusal::TimingOutOfRange(_) => {
                                    (ErrorCode::BadValue, "value", "timing", hint)
                                }
                            };
                            (code, "comparams.csv", line, column, kind, hint)
                        }
                    };
                    found.push((code, file, line, column, kind, hint));
                }
            }
        }
        for (code, file, line, column, kind, hint) in found {
            if reported.insert((file, line, column, code, kind)) {
                self.error(code, file, line, column, hint);
            }
        }
    }

    /// A variant pattern names its variant, a service in that variant's document, and a field of
    /// that service's positive response that is neither a constant nor shaped, and whose value
    /// the pattern can compare (4.2, ADR-306).
    fn variant_patterns(
        &mut self,
        services: &HashMap<ServiceName, ServiceInfo>,
        conversions: &HashMap<&str, &ConversionRow>,
    ) {
        let t = self.t;
        for row in &t.variant_patterns {
            // Each column is checked on its own, so an unknown variant hides no other error.
            let variant =
                self.variant_named("variant_patterns.csv", row.line, "variant", &row.variant);
            let Some(service) = services.get(&row.service) else {
                self.unknown(
                    "variant_patterns.csv",
                    row.line,
                    "service",
                    format!("no service {}", show(&row.service)),
                );
                continue;
            };
            if let Some(variant) = variant
                && !service.variants.contains(&variant)
                && !service.partial
            {
                self.unknown(
                    "variant_patterns.csv",
                    row.line,
                    "service",
                    format!(
                        "service {} is not in the document of {}",
                        show(&row.service),
                        row.variant
                    ),
                );
            }
            let field = t
                .fields
                .iter()
                .find(|f| service.response.as_ref() == Some(&f.container) && f.name == row.field);
            match field {
                Some(f) if f.constant.is_none() && f.shape.is_none() => {
                    self.pattern_value(row, f, conversions);
                }
                // A constant has no IR field to compare (5.3).
                Some(f) if f.constant.is_some() => self.unknown(
                    "variant_patterns.csv",
                    row.line,
                    "field",
                    format!("{} is a constant, not a field of the response", row.field),
                ),
                Some(_) => self.error(
                    ErrorCode::BadValue,
                    "variant_patterns.csv",
                    row.line,
                    "field",
                    format!("{} is a shaped field, not a scalar value", row.field),
                ),
                None => self.unknown(
                    "variant_patterns.csv",
                    row.line,
                    "field",
                    format!(
                        "the response of {} has no field {}",
                        show(&row.service),
                        row.field
                    ),
                ),
            }
        }
    }

    /// The pattern's field decodes to a value it can compare, and `expected` is written as that
    /// value's type takes it (4.2, ADR-306): a float, from a `float` field or a numeric
    /// conversion, is never compared; an integer takes one to eight bytes, a `bcd` field's as
    /// its digits.
    fn pattern_value(
        &mut self,
        row: &VariantPatternRow,
        field: &FieldRow,
        conversions: &HashMap<&str, &ConversionRow>,
    ) {
        let bad = |this: &mut Self, column: &str, hint: String| {
            this.error(
                ErrorCode::BadValue,
                "variant_patterns.csv",
                row.line,
                column,
                hint,
            );
        };
        if field.field_type == Some(FieldType::Float) {
            bad(
                self,
                "field",
                format!(
                    "{} is a float field, which a pattern cannot compare exactly",
                    row.field
                ),
            );
            return;
        }
        let integer = matches!(
            field.field_type,
            Some(FieldType::Uint | FieldType::Int | FieldType::Bcd)
        );
        // Only an integer may carry a numeric conversion (4.5), so another type with one is
        // reported by the field check, not here.
        let numeric = integer
            && field
                .conversion
                .as_deref()
                .and_then(|name| conversions.get(name))
                .is_some_and(|c| {
                    !matches!(
                        c.kind,
                        ConversionKind::Identity | ConversionKind::TextTable { .. }
                    )
                });
        if numeric {
            bad(
                self,
                "field",
                format!(
                    "{} has a numeric conversion, whose float value a pattern cannot compare \
                     exactly; compare a field with no conversion or a text table",
                    row.field
                ),
            );
            return;
        }
        let expected = &row.expected;
        if integer && expected.len() > 8 {
            bad(
                self,
                "expected",
                format!(
                    "{} is an integer, so the expected value takes one to eight bytes",
                    row.field
                ),
            );
            return;
        }
        // A fixed width bounds the values the field can decode to, and a pattern outside them
        // could never match.
        let fixed_bits = match field.length {
            // Any width for bytes; the integer arms below check theirs against 64.
            None | Some(Length::Fixed) => field.bits.filter(|&bits| bits >= 1),
            _ => None,
        };
        let number = expected.iter().fold(0u64, |n, &b| (n << 8) | u64::from(b));
        let outside = match (field.field_type, fixed_bits) {
            (Some(FieldType::Bcd), _) if expected.iter().any(|b| b >> 4 > 9 || b & 0x0F > 9) => {
                bad(
                    self,
                    "expected",
                    format!(
                        "{} is a bcd field, so the expected value is written as its digits, \
                         0 to 9",
                        row.field
                    ),
                );
                return;
            }
            (Some(FieldType::Bcd), Some(bits)) if bits <= 64 => {
                // Leading zero digits are allowed; the digits past the field's are not.
                let digits = expected.len() * 2 - leading_zero_digits(expected);
                digits > (bits / 4) as usize
            }
            (Some(FieldType::Uint), Some(bits)) if bits <= 64 => bits < 64 && number >> bits != 0,
            (Some(FieldType::Int), Some(bits)) if bits <= 64 && !expected.is_empty() => {
                // Sign-extend from the width the value is written in, then check the range.
                let shift = 64 - 8 * expected.len();
                let value = (number << shift).cast_signed() >> shift;
                bits < 64 && (value < -(1i64 << (bits - 1)) || value >= 1i64 << (bits - 1))
            }
            (Some(FieldType::Bytes), Some(bits)) => expected.len() > (bits / 8) as usize,
            _ => false,
        };
        if outside {
            bad(
                self,
                "expected",
                format!(
                    "{} cannot hold the expected value in its {} bits, so the pattern could \
                     never match",
                    row.field,
                    fixed_bits.unwrap_or(0)
                ),
            );
            return;
        }
        let text = matches!(
            field.field_type,
            Some(FieldType::Ascii | FieldType::Utf8 | FieldType::Unicode2)
        );
        if text && std::str::from_utf8(expected).is_err() {
            bad(
                self,
                "expected",
                format!(
                    "{} is text, which is compared in UTF-8, so the expected value must be \
                     UTF-8",
                    row.field
                ),
            );
        }
    }

    /// An NRC names a service in each of its variants' documents, and a text (4.9).
    fn nrcs(
        &mut self,
        nrcs: &[Variants],
        services: &HashMap<ServiceName, ServiceInfo>,
        texts: &HashSet<String>,
    ) {
        let t = self.t;
        for (row, variants) in t.nrcs.iter().zip(nrcs) {
            if let Some(name) = &row.service {
                match services.get(name) {
                    None => self.unknown(
                        "nrcs.csv",
                        row.line,
                        "service",
                        format!("no service {}", show(name)),
                    ),
                    Some(service) => {
                        let missing: Vec<&str> = variants
                            .difference(&service.variants)
                            .map(|&v| t.variants[v].name.as_str())
                            .collect();
                        if !missing.is_empty() && !service.partial {
                            self.unknown(
                                "nrcs.csv",
                                row.line,
                                "service",
                                format!(
                                    "service {} is not in the document of {}",
                                    show(name),
                                    missing.join(", ")
                                ),
                            );
                        }
                    }
                }
            }
            self.text("nrcs.csv", row.line, "text", row.text.as_deref(), texts);
        }
    }

    fn text(
        &mut self,
        file: &str,
        line: Line,
        column: &str,
        key: Option<&str>,
        texts: &HashSet<String>,
    ) {
        if let Some(key) = key
            && !texts.contains(key)
        {
            self.unknown(file, line, column, format!("no text {key} in texts.csv"));
        }
    }

    /// A text table's default text exists (4.5).
    fn conversions(&mut self, texts: &HashSet<String>) {
        for row in &self.t.conversions {
            if let ConversionKind::TextTable { default_text } = &row.kind {
                self.text(
                    "conversions.csv",
                    row.line,
                    "default_text",
                    default_text.as_deref(),
                    texts,
                );
            }
        }
    }

    /// Each `conversion_scales.csv` row by its conversion's kind, and each conversion's rows
    /// together (4.5).
    fn conversion_scales(
        &mut self,
        conversions: &HashMap<&str, &ConversionRow>,
        texts: &HashSet<String>,
    ) {
        const FILE: &str = "conversion_scales.csv";
        let t = self.t;
        // Per conversion: the number of its rows, the ranges of a scale-linear conversion and the
        // last internal value of an interpolation.
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut ranges: HashMap<&str, Vec<(f64, f64, Line)>> = HashMap::new();
        let mut last_internal: HashMap<&str, f64> = HashMap::new();
        for row in &t.conversion_scales {
            let Some(conversion) = conversions.get(row.conversion.as_str()) else {
                self.unknown(
                    FILE,
                    row.line,
                    "conversion",
                    format!("no conversion {} in conversions.csv", row.conversion),
                );
                continue;
            };
            *counts.entry(conversion.name.as_str()).or_default() += 1;
            let present = [
                ("lower", row.lower.is_some()),
                ("upper", row.upper.is_some()),
                ("numerator", row.numerator.is_some()),
                ("denominator", row.denominator.is_some()),
                ("offset", row.offset.is_some()),
                ("text", row.text.is_some()),
                ("internal", row.internal.is_some()),
                ("physical", row.physical.is_some()),
            ];
            let used: &[&str] = match conversion.kind {
                ConversionKind::ScaleLinear => {
                    &["lower", "upper", "numerator", "denominator", "offset"]
                }
                ConversionKind::TextTable { .. } => &["lower", "upper", "text"],
                ConversionKind::Interpolation => &["internal", "physical"],
                _ => {
                    self.error(
                        ErrorCode::BadValue,
                        FILE,
                        row.line,
                        "conversion",
                        format!(
                            "a {} conversion takes no conversion_scales.csv rows",
                            conversion.kind.keyword()
                        ),
                    );
                    continue;
                }
            };
            for (column, set) in present {
                if set && !used.contains(&column) {
                    self.error(
                        ErrorCode::BadValue,
                        FILE,
                        row.line,
                        column,
                        format!(
                            "{column} is not used by a {} conversion and must be empty",
                            conversion.kind.keyword()
                        ),
                    );
                }
            }
            let name = conversion.name.as_str();
            match conversion.kind {
                ConversionKind::ScaleLinear => {
                    if let Some((lower, upper)) = self.limits(row, values::float, |a, b| a <= b) {
                        let earlier = ranges.entry(name).or_default();
                        if let Some(&(_, _, line)) =
                            earlier.iter().find(|(l, u, _)| lower <= *u && *l <= upper)
                        {
                            self.error(
                                ErrorCode::BadValue,
                                FILE,
                                row.line,
                                "lower",
                                format!("the range overlaps the scale on line {line}"),
                            );
                        }
                        earlier.push((lower, upper, row.line));
                    }
                }
                ConversionKind::TextTable { .. } => {
                    self.limits(
                        row,
                        |c| values::integer_in(c, true, i64::MIN, i64::MAX),
                        |a, b| a <= b,
                    );
                    if row.text.is_none() {
                        self.error(
                            ErrorCode::MissingColumn,
                            FILE,
                            row.line,
                            "text",
                            "a text-table row needs a text".into(),
                        );
                    }
                    self.text(FILE, row.line, "text", row.text.as_deref(), texts);
                }
                ConversionKind::Interpolation => {
                    for (column, value) in [("internal", row.internal), ("physical", row.physical)]
                    {
                        if value.is_none() {
                            self.error(
                                ErrorCode::MissingColumn,
                                FILE,
                                row.line,
                                column,
                                format!("an interpolation row needs {column}"),
                            );
                        }
                    }
                    if let Some(internal) = row.internal {
                        if let Some(&last) = last_internal.get(name)
                            && internal <= last
                        {
                            self.error(
                                ErrorCode::BadValue,
                                FILE,
                                row.line,
                                "internal",
                                format!("internal values must ascend strictly (after {last})"),
                            );
                        }
                        last_internal.insert(name, internal);
                    }
                }
                _ => {}
            }
        }
        for row in &t.conversions {
            let needed = match row.kind {
                ConversionKind::ScaleLinear => 1,
                ConversionKind::Interpolation => 2,
                _ => 0,
            };
            let have = counts.get(row.name.as_str()).copied().unwrap_or(0);
            if have < needed {
                self.error(
                    ErrorCode::MissingColumn,
                    "conversions.csv",
                    row.line,
                    "kind",
                    format!(
                        "a {} conversion needs at least {needed} conversion_scales.csv row(s), {} has {have}",
                        row.kind.keyword(),
                        row.name
                    ),
                );
            }
        }
    }

    /// The `lower` and `upper` cells of a scale row, parsed by its conversion's kind; `upper`
    /// defaults to `lower`, and `lower` may not exceed it.
    fn limits<T: Copy>(
        &mut self,
        row: &ConversionScaleRow,
        parse: impl Fn(&str) -> values::Parsed<T>,
        in_order: impl Fn(T, T) -> bool,
    ) -> Option<(T, T)> {
        const FILE: &str = "conversion_scales.csv";
        if row.lower.is_none() {
            self.error(
                ErrorCode::MissingColumn,
                FILE,
                row.line,
                "lower",
                "the row needs a lower limit".into(),
            );
        }
        let mut cell = |column: &str, text: Option<&String>| -> Result<Option<T>, ()> {
            match text {
                None => Ok(None),
                Some(text) => parse(text).map(Some).map_err(|hint| {
                    self.error(ErrorCode::BadValue, FILE, row.line, column, hint);
                }),
            }
        };
        let lower = cell("lower", row.lower.as_ref());
        let upper = cell("upper", row.upper.as_ref());
        let (lower, upper) = (lower.ok()??, upper.ok()?);
        let upper = upper.unwrap_or(lower);
        if !in_order(lower, upper) {
            self.error(
                ErrorCode::BadValue,
                FILE,
                row.line,
                "upper",
                "upper is below lower".into(),
            );
            return None;
        }
        Some((lower, upper))
    }

    /// A DTC's text and layouts exist, and those layouts hold no shaped field (4.11).
    fn dtcs(&mut self, _dtcs: &[Variants], layouts: &HashSet<&str>, texts: &HashSet<String>) {
        let t = self.t;
        // A layout a DTC names has no shaped field, since a DTC definition holds no layouts; the
        // field is reported once, however many DTCs name its layout.
        let named: HashSet<&str> = t
            .dtcs
            .iter()
            .flat_map(|r| [Some(&r.status), r.snapshot.as_ref(), r.extended.as_ref()])
            .flatten()
            .map(String::as_str)
            .collect();
        for field in &t.fields {
            if let Container::Layout(layout) = &field.container
                && named.contains(layout.as_str())
                && field.shape.is_some()
            {
                self.error(
                    ErrorCode::BadValue,
                    "fields.csv",
                    field.line,
                    "shape",
                    format!("layout {layout} is named by a DTC and cannot hold a shaped field"),
                );
            }
        }
        for row in &t.dtcs {
            self.text("dtcs.csv", row.line, "text", row.text.as_deref(), texts);
            for (column, layout) in [
                ("status", Some(&row.status)),
                ("snapshot", row.snapshot.as_ref()),
                ("extended", row.extended.as_ref()),
            ] {
                if let Some(layout) = layout
                    && !layouts.contains(layout.as_str())
                {
                    self.unknown(
                        "dtcs.csv",
                        row.line,
                        column,
                        format!("no layout {layout} in layouts.csv"),
                    );
                }
            }
        }
    }

    /// Every flash session has a segment, every segment a session, and one session's segments
    /// do not overlap (4.12).
    fn flash(&mut self, _sessions: &[Variants]) {
        let t = self.t;
        let mut by_session: HashMap<&str, Vec<(u128, u128, Line)>> = HashMap::new();
        for row in &t.flash_segments {
            if !t.flash_sessions.iter().any(|s| s.name == row.session) {
                self.unknown(
                    "flash_segments.csv",
                    row.line,
                    "session",
                    format!("no flash session {} in flash_sessions.csv", row.session),
                );
                continue;
            }
            let start = u128::from(row.start_address);
            let end = start + u128::from(row.length);
            let earlier = by_session.entry(row.session.as_str()).or_default();
            if let Some(&(_, _, line)) = earlier.iter().find(|(s, e, _)| start < *e && *s < end) {
                self.error(
                    ErrorCode::Duplicate,
                    "flash_segments.csv",
                    row.line,
                    "start_address",
                    format!("the address range overlaps the segment on line {line}"),
                );
            }
            earlier.push((start, end, row.line));
        }
        for row in &t.flash_sessions {
            if !by_session.contains_key(row.name.as_str()) {
                self.error(
                    ErrorCode::MissingColumn,
                    "flash_sessions.csv",
                    row.line,
                    "name",
                    format!(
                        "flash session {} has no segment in flash_segments.csv",
                        row.name
                    ),
                );
            }
        }
    }

    /// The services that identity and precondition sources name exist in each of the row's
    /// variants and are generated DID reads (4.13, 4.14): the single-DID 0x22 read the agent's
    /// source table resolves, so the check sends nothing that changes the ECU (ADR-336 item 1).
    /// Their fields are checked with the other field rules.
    fn restart_sources(
        &mut self,
        identity: &[Variants],
        preconditions: &[Variants],
        services: &HashMap<ServiceName, ServiceInfo>,
    ) {
        let t = self.t;
        for (row, variants) in t.identity.iter().zip(identity) {
            self.read_service(
                "identity.csv",
                row.line,
                "service",
                &row.service,
                variants,
                services,
            );
        }
        for (row, variants) in t.preconditions.iter().zip(preconditions) {
            for (column, source) in [
                ("default_source", Some(&row.default_source)),
                ("programming_source", row.programming_source.as_ref()),
            ] {
                if let Some(SourceRef::Service { service, .. }) = source {
                    self.read_service(
                        "preconditions.csv",
                        row.line,
                        column,
                        service,
                        variants,
                        services,
                    );
                }
            }
        }
    }

    fn read_service(
        &mut self,
        file: &'static str,
        line: Line,
        column: &str,
        name: &ServiceName,
        variants: &Variants,
        services: &HashMap<ServiceName, ServiceInfo>,
    ) {
        let Some(service) = services.get(name) else {
            self.unknown(file, line, column, format!("no service {}", show(name)));
            return;
        };
        let missing: Vec<&str> = variants
            .difference(&service.variants)
            .map(|&v| self.t.variants[v].name.as_str())
            .collect();
        if !missing.is_empty() && !service.partial && !self.partial.contains(&(file, line)) {
            let hint = format!(
                "service {} is not in the document of {}",
                show(name),
                missing.join(", ")
            );
            self.unknown(file, line, column, hint);
        }
        if name.generated != Some(Generated::Read) {
            self.error(
                ErrorCode::BadValue,
                file,
                line,
                column,
                format!(
                    "{} is not a generated DID read (<did>.read); a source reads one DID with \
                     ReadDataByIdentifier",
                    show(name)
                ),
            );
        }
    }

    /// A field's container belongs to a row that exists (a routine container to a sub-function
    /// the routine has), and its conversion, unit, layout and `ref` exist; `ref` names a field
    /// earlier in the same container (5.1, 5.2). A DID needs a field (4.7).
    fn fields(
        &mut self,
        conversions: &HashMap<&str, &ConversionRow>,
        units: &HashSet<String>,
        layouts: &HashSet<&str>,
    ) {
        const FILE: &str = "fields.csv";
        let t = self.t;
        let mut seen: HashMap<&Container, HashSet<&str>> = HashMap::new();
        for row in &t.fields {
            let owner = match &row.container {
                Container::Request(name) | Container::Response(name) => t
                    .services
                    .iter()
                    .any(|s| &s.name == name)
                    .then_some(())
                    .ok_or_else(|| format!("no service {name} in services.csv")),
                Container::Did(name) => t
                    .dids
                    .iter()
                    .any(|d| &d.name == name)
                    .then_some(())
                    .ok_or_else(|| format!("no DID {name} in dids.csv")),
                Container::Layout(name) => layouts
                    .contains(name.as_str())
                    .then_some(())
                    .ok_or_else(|| format!("no layout {name} in layouts.csv")),
                Container::Routine { routine, part, .. } => {
                    match t.routines.iter().find(|r| &r.name == routine) {
                        None => Err(format!("no routine {routine} in routines.csv")),
                        Some(r) => {
                            let has = match part {
                                RoutinePart::Start => r.start,
                                RoutinePart::Stop => r.stop,
                                RoutinePart::Results => r.results,
                            };
                            has.then_some(()).ok_or_else(|| {
                                format!("routine {routine} does not have that sub-function")
                            })
                        }
                    }
                }
            };
            if let Err(hint) = owner {
                self.unknown(FILE, row.line, "container", hint);
            }
            if let Some(conversion) = &row.conversion
                && !conversions.contains_key(conversion.as_str())
            {
                self.unknown(
                    FILE,
                    row.line,
                    "conversion",
                    format!("no conversion {conversion} in conversions.csv"),
                );
            }
            if let Some(unit) = &row.unit
                && !units.contains(unit)
            {
                self.unknown(
                    FILE,
                    row.line,
                    "unit",
                    format!("no unit {unit} in units.csv"),
                );
            }
            if let Some(layout) = &row.layout
                && !layouts.contains(layout.as_str())
            {
                self.unknown(
                    FILE,
                    row.line,
                    "layout",
                    format!("no layout {layout} in layouts.csv"),
                );
            }
            let earlier = seen.entry(&row.container).or_default();
            if let Some(reference) = &row.reference
                && !earlier.contains(reference.as_str())
            {
                let named = |f: &&FieldRow| f.name == *reference;
                if t.fields
                    .iter()
                    .filter(named)
                    .any(|f| f.container == row.container)
                {
                    self.error(
                        ErrorCode::BadValue,
                        FILE,
                        row.line,
                        "ref",
                        format!("{reference} comes after this field in the container"),
                    );
                } else if t.fields.iter().any(|f| named(&f)) {
                    // A field of another container cannot be tied to one occurrence (5.2).
                    self.error(
                        ErrorCode::Unsupported,
                        FILE,
                        row.line,
                        "ref",
                        format!("{reference} is a field of another container"),
                    );
                } else {
                    self.unknown(FILE, row.line, "ref", format!("no field {reference}"));
                }
            }
            earlier.insert(row.name.as_str());
        }
        for did in &t.dids {
            if !t
                .fields
                .iter()
                .any(|f| matches!(&f.container, Container::Did(name) if name == &did.name))
            {
                self.error(
                    ErrorCode::MissingColumn,
                    "dids.csv",
                    did.line,
                    "name",
                    format!("DID {} has no field in fields.csv", did.name),
                );
            }
        }
    }

    /// A `repeats.csv` or `select_cases.csv` row names a field of `fields.csv`, and a case's
    /// layout exists (5.4).
    fn nested(&mut self, layouts: &HashSet<&str>) {
        let t = self.t;
        let exists = |container: &Container, field: &str| {
            t.fields
                .iter()
                .any(|f| &f.container == container && f.name == field)
        };
        for row in &t.repeats {
            if !exists(&row.container, &row.field) {
                self.unknown(
                    "repeats.csv",
                    row.line,
                    "field",
                    format!("no field {} in that container of fields.csv", row.field),
                );
            }
        }
        for row in &t.select_cases {
            if !exists(&row.container, &row.field) {
                self.unknown(
                    "select_cases.csv",
                    row.line,
                    "field",
                    format!("no field {} in that container of fields.csv", row.field),
                );
            }
            if let Some(layout) = &row.layout
                && !layouts.contains(layout.as_str())
            {
                self.unknown(
                    "select_cases.csv",
                    row.line,
                    "layout",
                    format!("no layout {layout} in layouts.csv"),
                );
            }
        }
    }

    /// Two rows that would put two definitions of one thing into one variant's document (3,
    /// 4.3, 4.9): the later row is reported once. A ComParam declared twice is judged with the
    /// rest of the declared link ([`Resolver::declared_links`]).
    #[expect(clippy::too_many_arguments, reason = "one scope list per scoped table")]
    fn per_variant_duplicates(
        &mut self,
        protocols: &[Variants],
        dids: &[Variants],
        routines: &[Variants],
        io_controls: &[Variants],
        nrcs: &[Variants],
        dtcs: &[Variants],
        flash_sessions: &[Variants],
        identity: &[Variants],
        preconditions: &[Variants],
    ) {
        let t = self.t;
        self.unique_per_variant(
            "protocols.csv",
            "name",
            t.protocols
                .iter()
                .zip(protocols)
                .map(|(r, v)| (r.line, v, r.name.clone(), format!("protocol {}", r.name))),
        );
        self.unique_per_variant(
            "dids.csv",
            "did",
            t.dids
                .iter()
                .zip(dids)
                .map(|(r, v)| (r.line, v, r.did, format!("DID 0x{:04X}", r.did))),
        );
        self.unique_per_variant(
            "routines.csv",
            "rid",
            t.routines
                .iter()
                .zip(routines)
                .map(|(r, v)| (r.line, v, r.rid, format!("routine 0x{:04X}", r.rid))),
        );
        self.unique_per_variant(
            "io_controls.csv",
            "did",
            t.io_controls.iter().zip(io_controls).map(|(r, v)| {
                let shown = format!("an IO control item of DID {}", r.did);
                (r.line, v, r.did.as_str(), shown)
            }),
        );
        self.unique_per_variant(
            "nrcs.csv",
            "nrc",
            t.nrcs.iter().zip(nrcs).map(|(r, v)| {
                let service = r
                    .service
                    .as_ref()
                    .map_or_else(|| "every service".to_owned(), show);
                (
                    r.line,
                    v,
                    (r.service.clone(), r.nrc),
                    format!("NRC 0x{:02X} for {service}", r.nrc),
                )
            }),
        );
        self.unique_per_variant(
            "dtcs.csv",
            "code",
            t.dtcs
                .iter()
                .zip(dtcs)
                .map(|(r, v)| (r.line, v, r.code, format!("DTC 0x{:06X}", r.code))),
        );
        self.unique_per_variant(
            "flash_sessions.csv",
            "id",
            t.flash_sessions
                .iter()
                .zip(flash_sessions)
                .map(|(r, v)| (r.line, v, r.id, format!("flash session {}", r.id))),
        );
        self.unique_per_variant(
            "identity.csv",
            "kind",
            t.identity.iter().zip(identity).map(|(r, v)| {
                let kind = identity_name(r.kind);
                (r.line, v, kind, format!("identity {kind}"))
            }),
        );
        self.unique_per_variant(
            "preconditions.csv",
            "kind",
            t.preconditions.iter().zip(preconditions).map(|(r, v)| {
                let kind = precondition_name(r.kind);
                (r.line, v, kind, format!("precondition {kind}"))
            }),
        );
    }

    fn unique_per_variant<'v, K: Eq + std::hash::Hash + Clone>(
        &mut self,
        file: &str,
        column: &str,
        rows: impl IntoIterator<Item = (Line, &'v Variants, K, String)>,
    ) {
        let mut first: HashMap<(usize, K), Line> = HashMap::new();
        for (line, variants, key, shown) in rows {
            let mut clash: Option<(Line, usize)> = None;
            for &v in variants {
                match first.get(&(v, key.clone())) {
                    Some(&earlier) => {
                        clash.get_or_insert((earlier, v));
                    }
                    None => {
                        first.insert((v, key.clone()), line);
                    }
                }
            }
            if let Some((earlier, v)) = clash {
                let variant = self.t.variants[v].name.clone();
                self.error(
                    ErrorCode::Duplicate,
                    file,
                    line,
                    column,
                    format!("{shown} is already defined for {variant} on line {earlier}"),
                );
            }
        }
    }
}

fn show(service: &ServiceName) -> String {
    match service.generated {
        None => service.name.clone(),
        Some(generated) => format!("{}.{}", service.name, generated.suffix()),
    }
}

/// How many of the leading BCD digits in `digits` are 0.
fn leading_zero_digits(digits: &[u8]) -> usize {
    digits
        .iter()
        .flat_map(|b| [b >> 4, b & 0x0F])
        .take_while(|&d| d == 0)
        .count()
}
