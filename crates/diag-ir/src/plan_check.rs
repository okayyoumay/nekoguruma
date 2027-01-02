//! What an identification plan must satisfy before any link opens (design 5.7.2, 8.8.2,
//! ADR-395, ADR-399, ADR-401, ADR-403), and the reads it resolves to. The agent runs an
//! identification job from the result; the server refuses the offline-kit mark of a plan that
//! does not pass (ADR-612).

use serde::Serialize;

use crate::declaration::{DataKind, EcuVariant, LengthKind};
use crate::decode::ExpectedKind;
use crate::identify::{IdentifyError, identification_request_of, identification_requests};
use crate::link::{self, BUS_TYPE_DWCAN, DeclaredLink, LinkRefusal, PROTOCOL_UDS_ON_CAN};
use crate::plan::{Component, FieldRule, IdentificationPlan, Sha256, Source, hex};
use crate::policy::{ApplicationLayer, declared_sid};
use crate::sources::{ServiceField, ServiceSources, vin_source_field};

/// The link of a plan's document, as the checks and the grouping of its reads need it.
pub trait PlanLink: Clone + Sized {
    /// Why a variant declares no link that a job can open.
    type Error: std::error::Error + Send + Sync + 'static;
    /// The link `variant` declares, or why it declares none that a job can open.
    fn of_variant(variant: &EcuVariant<'_>) -> Result<Self, Self::Error>;
    /// The bus and the identifiers of the link.
    fn endpoint(&self) -> EndpointKey;
    /// The further ComParams the link sets, by name.
    fn params(&self) -> &[(String, u32)];
    /// Raises each timing to `other`'s when that is larger (ADR-395 item 6).
    fn raise_timings(&mut self, other: &Self);
}

impl PlanLink for DeclaredLink {
    type Error = LinkRefusal;

    fn of_variant(variant: &EcuVariant<'_>) -> Result<Self, LinkRefusal> {
        link::of_variant(variant)
    }

    fn endpoint(&self) -> EndpointKey {
        EndpointKey {
            bus: BusKey {
                protocol: PROTOCOL_UDS_ON_CAN.to_owned(),
                bus_type: BUS_TYPE_DWCAN.to_owned(),
                baud_rate: self.baud_rate,
            },
            tx_id: self.tx_id,
            rx_id: self.rx_id,
        }
    }

    fn params(&self) -> &[(String, u32)] {
        &self.params
    }

    fn raise_timings(&mut self, other: &Self) {
        self.p2_max_us = self.p2_max_us.max(other.p2_max_us);
        self.p2_star_us = self.p2_star_us.max(other.p2_star_us);
        self.rc78_completion_us = self.rc78_completion_us.max(other.rc78_completion_us);
        raise_timing_params(&mut self.params, &other.params);
    }
}

/// Raises each timing ComParam of `target` to `from`'s when that is larger, adding one `target`
/// lacks: a larger value only makes the tester wait longer or send later (ADR-395 item 6).
pub fn raise_timing_params(target: &mut Vec<(String, u32)>, from: &[(String, u32)]) {
    for (name, value) in from.iter().filter(|(name, _)| is_timing(name)) {
        match target
            .iter_mut()
            .find(|(known, _)| known.eq_ignore_ascii_case(name))
        {
            Some((_, largest)) => *largest = (*largest).max(*value),
            None => target.push((name.clone(), *value)),
        }
    }
}

/// Why a plan does not pass [`check_plan`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanCheckRefusal {
    /// A service that a variant pattern or a rule source names is not in the read-only set of
    /// its application layer, or the document does not declare it (ADR-327 item 1).
    #[error(
        "document {document} names service {service}, which is not a declared read-only service"
    )]
    NotReadOnly { document: String, service: u32 },
    #[error("document {document} has no field {field} in the response of service {service}")]
    UnknownField {
        document: String,
        service: u32,
        field: u32,
    },
    /// Declared links in one presence group (a bus and a functional identifier) that differ in
    /// a ComParam other than a timing (ADR-395 item 6).
    #[error(
        "documents {first} and {second} are in one presence group and declare different ComParams"
    )]
    ComParamsDiffer { first: String, second: String },
    /// One resource (the same protocol, bus type and pins) declared at two baud rates.
    #[error("documents {first} and {second} declare one resource at two baud rates")]
    BaudRatesDiffer { first: String, second: String },
    /// A VIN rule's source that the identification job cannot read as a VIN: the document does
    /// not declare it in the shape of the ADR-345 table, or it is not 17 bytes of ASCII text
    /// (ADR-399 item 2).
    #[error("document {document} cannot give a VIN from service {service} field {field}: {why}")]
    VinSource {
        document: String,
        service: u32,
        field: u32,
        why: String,
    },
    /// A service a variant pattern names whose identification request cannot be built without
    /// values (ADR-401): known before any link opens.
    #[error(
        "document {document} cannot build the identification request of service {service}: {why}"
    )]
    IdentificationRequest {
        document: String,
        service: u32,
        why: String,
    },
    /// A field rule's source that the identification job cannot judge: its request needs values,
    /// its field is one a variant pattern could not compare (ADR-306 item 5), its expected value
    /// could never match, or the sources of one component on one request decode to different
    /// kinds (ADR-403).
    #[error(
        "document {document} cannot give a field rule value from service {service} field {field}: {why}"
    )]
    FieldSource {
        document: String,
        service: u32,
        field: u32,
        why: String,
    },
    #[error("document {document} declares functional identifier {functional_id:#x}: {why}")]
    BadFunctionalId {
        document: String,
        functional_id: u32,
        why: &'static str,
    },
}

/// The bus a link is on: the resource the agent resolves for it (protocol short name and bus
/// type, ADR-319) with its baud rate, so two spellings of one stack that ADR-324 item 2
/// accepts name the same bus. The DLC pins follow from the bus type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusKey {
    pub protocol: String,
    pub bus_type: String,
    pub baud_rate: u32,
}

/// An ECU's physical address: its bus and the request and response identifiers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EndpointKey {
    pub bus: BusKey,
    pub tx_id: u32,
    pub rx_id: u32,
}

/// A declared link, with the functional identifier its protocol declares (0 when none).
#[derive(Debug)]
pub struct DocumentLink<L> {
    pub document: Sha256,
    pub link: L,
    pub functional_id: u32,
}

/// One read of the VIN: the sources that one request on one link answers (ADR-399 item 1).
#[derive(Debug)]
pub struct VinReadPlan<L> {
    /// The endpoint the read goes to; `None` for sources whose document's link ADR-324 refuses.
    pub endpoint: Option<EndpointKey>,
    /// The first declared link of the read with the largest timings of its sources' links;
    /// `None` when the link is refused, and the read is never made.
    pub link: Option<L>,
    /// The ComParams of the link other than the timings, which the sources of one read share.
    pub non_timing: Vec<(String, u32)>,
    /// The document of the sources whose link is refused.
    pub refused: Option<Sha256>,
    /// The whole request, SID first.
    pub request: Vec<u8>,
    /// The sources decoded from the one response, with how each is read.
    pub declarations: Vec<(Source, ServiceField)>,
}

/// A document's identification requests: each pattern service with its whole request.
type DocumentRequests = (Sha256, Vec<(u32, Vec<u8>)>);

/// A (document, service) declaration of a request: `pattern` when a variant pattern names it,
/// which counts for conclusiveness (ADR-327 item 3); a rule-only declaration is read for a field
/// rule's source (ADR-403).
#[derive(Debug, Clone, Copy)]
pub struct Declaration {
    pub document: Sha256,
    pub service: u32,
    pub pattern: bool,
}

/// One identification request of a link group and the declarations that share its bytes.
#[derive(Debug)]
pub struct RequestPlan {
    /// The whole request, SID first.
    pub request: Vec<u8>,
    /// The declarations whose identification request these bytes are.
    pub declarations: Vec<Declaration>,
}

/// The variants of one definition at one endpoint that share a link: equal ComParams other than
/// the timings (ADR-401).
#[derive(Debug)]
pub struct LinkGroup<L> {
    /// The first document's declared link with the largest timings of the group; `None` when the
    /// documents' link is refused and nothing opens.
    pub link: Option<L>,
    /// The ComParams of the link other than the timings.
    pub non_timing: Vec<(String, u32)>,
    pub documents: Vec<Sha256>,
    pub requests: Vec<RequestPlan>,
}

impl<L> LinkGroup<L> {
    /// Whether the run opens a link for the group: it has a link and a request to send.
    pub fn opens(&self) -> bool {
        self.link.is_some() && !self.requests.is_empty()
    }
}

/// The read of one ECU definition at one endpoint: its variants grouped by declared link
/// (ADR-401).
#[derive(Debug)]
pub struct EcuReadPlan<L> {
    pub definition: String,
    /// `None` for the documents whose link ADR-324 refuses.
    pub endpoint: Option<EndpointKey>,
    pub groups: Vec<LinkGroup<L>>,
}

impl<L> EcuReadPlan<L> {
    /// Whether the run opens a link for some group of the read.
    pub fn opens(&self) -> bool {
        self.groups.iter().any(LinkGroup::opens)
    }
}

/// What a field rule's source decodes to, as far as its declaration tells (ADR-403): text or not,
/// and the data kind with the bit length of a fixed-length field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceType {
    text: bool,
    fixed: Option<(DataKind, u32)>,
}

impl SourceType {
    /// Whether a response could decode to one value through both: a text and bytes never equal,
    /// and fields of one data kind at different fixed lengths never agree.
    fn can_agree(self, other: Self) -> bool {
        self.text == other.text
            && match (self.fixed, other.fixed) {
                (Some((a, bits)), Some((b, other_bits))) if a == b => bits == other_bits,
                _ => true,
            }
    }
}

/// The field rules' sources of one component on one request of one link group of one read: the
/// sources decode the one response, and the component's value is established when they agree
/// (ADR-327 item 4, ADR-403).
#[derive(Debug)]
pub struct RuleFieldPlan {
    /// Index into `PlanLayout::ecu_reads` (a definition at an endpoint).
    pub read: usize,
    /// Indexes of the link group and of its request.
    pub group: usize,
    pub request: usize,
    pub component: Component,
    /// How the sources' values read a rule's expected value; equal for every source.
    pub kind: ExpectedKind,
    /// What each source decodes to, which the plan check requires to be able to agree.
    types: Vec<SourceType>,
    /// Deduplicated, in plan order (candidate order, then rule order).
    pub sources: Vec<Source>,
}

/// What a plan that passed resolves to.
#[derive(Debug)]
pub struct PlanLayout<L> {
    pub links: Vec<DocumentLink<L>>,
    /// The documents whose link cannot be opened, with why; their reads are never made.
    pub refused_links: Vec<(Sha256, String)>,
    /// The VIN reads, in the order the plan's VIN rules first name their sources.
    pub vin_reads: Vec<VinReadPlan<L>>,
    /// The ECU reads, definition by definition in plan order (ADR-401).
    pub ecu_reads: Vec<EcuReadPlan<L>>,
    /// Every candidate's field rules, with the candidate's id, in plan order.
    pub field_rules: Vec<(String, FieldRule)>,
    /// The rule fields of the ECU reads, in plan order (ADR-403).
    pub rule_fields: Vec<RuleFieldPlan>,
}

/// The checks that run before any link opens: every service a pattern or a rule source names
/// is read-only and declared, every VIN rule's source is a 17-byte ASCII field in the shape of
/// the ADR-345 table (ADR-399 item 2), every document's link is derived (a link ADR-324 refuses
/// is reported, not refused), and the links of one bus agree in their ComParams other than the
/// timings.
///
/// `documents` are the variants of the documents the plan names, each under its hash, and `plan`
/// is a decoded one, so every source names one of them.
pub fn check_plan<L: PlanLink>(
    plan: &IdentificationPlan,
    documents: &[(Sha256, EcuVariant<'_>)],
) -> Result<PlanLayout<L>, PlanCheckRefusal> {
    let variant_of = |hash: &Sha256| {
        documents
            .iter()
            .find(|(known, _)| known == hash)
            .map(|(_, variant)| *variant)
            .expect("validate: every source names a listed document")
    };
    // Every document's identification requests, built before any link opens (ADR-401).
    let mut requests: Vec<DocumentRequests> = Vec::new();
    for (hash, variant) in documents {
        for pattern in variant.patterns().into_iter().flatten() {
            check_read_only(hash, variant, pattern.service_id())?;
        }
        let built = identification_requests(variant).map_err(|error| {
            PlanCheckRefusal::IdentificationRequest {
                document: hex(hash),
                service: match &error {
                    IdentifyError::Incomplete(service, _)
                    | IdentifyError::Encode { service, .. } => *service,
                    _ => 0,
                },
                why: error.to_string(),
            }
        })?;
        requests.push((*hash, built));
    }
    // The VIN rules' sources, each once, in plan order.
    let mut vin_sources: Vec<(Source, ServiceField)> = Vec::new();
    // Every field rule's whole request and expected kind, in plan order (ADR-403).
    let mut field_checks: Vec<(Vec<u8>, ExpectedKind, SourceType)> = Vec::new();
    for candidate in &plan.candidates {
        let sources = candidate
            .vin_rules
            .iter()
            .map(|rule| &rule.source)
            .chain(candidate.field_rules.iter().map(|rule| &rule.source));
        for source in sources {
            let variant = variant_of(&source.document);
            check_read_only(&source.document, &variant, source.service)?;
            let has_field = variant
                .services()
                .into_iter()
                .flatten()
                .find(|service| service.id() == source.service)
                .and_then(|service| service.positive()?.fields())
                .is_some_and(|fields| fields.iter().any(|field| field.id() == source.field));
            if !has_field {
                return Err(PlanCheckRefusal::UnknownField {
                    document: hex(&source.document),
                    service: source.service,
                    field: source.field,
                });
            }
        }
        for rule in &candidate.field_rules {
            let variant = variant_of(&rule.source.document);
            field_checks.push(check_field_rule(&variant, rule)?);
        }
        for rule in &candidate.vin_rules {
            if vin_sources.iter().any(|(known, _)| *known == rule.source) {
                continue;
            }
            let variant = variant_of(&rule.source.document);
            let vin_source = |why: String| PlanCheckRefusal::VinSource {
                document: hex(&rule.source.document),
                service: rule.source.service,
                field: rule.source.field,
                why,
            };
            let field = vin_source_field(&variant, rule.source.service, rule.source.field)
                .map_err(vin_source)?;
            // The shape the table accepts of one entry (a single-identifier read); the ids are
            // local to a document, so entries of several documents are not tabled together.
            ServiceSources::new(vec![field.clone()])
                .map_err(|error| vin_source(error.to_string()))?;
            vin_sources.push((rule.source, field));
        }
    }
    let mut links: Vec<DocumentLink<L>> = Vec::new();
    let mut refused_links = Vec::new();
    for (hash, variant) in documents {
        // A functional identifier too wide refuses the whole plan before any link is judged,
        // whatever else the document's link has wrong (ADR-395, ADR-406). A document with no
        // protocol or several has none to judge; `declared` refuses it below.
        let protocols: Vec<_> = variant.protocols().into_iter().flatten().collect();
        let functional_id = link::only_protocol(&protocols).map_or(0, |only| only.functional_id());
        if link::wide_identifier(link::Identifier::Functional, functional_id).is_some() {
            return Err(PlanCheckRefusal::BadFunctionalId {
                document: hex(hash),
                functional_id,
                why: "only 11-bit identifiers are supported, as for the physical ones",
            });
        }
        match L::of_variant(variant) {
            Ok(link) => {
                let new_bus = link.endpoint().bus;
                for other in &links {
                    let bus = other.link.endpoint().bus;
                    let same_resource =
                        bus.protocol == new_bus.protocol && bus.bus_type == new_bus.bus_type;
                    if same_resource && bus.baud_rate != new_bus.baud_rate {
                        return Err(PlanCheckRefusal::BaudRatesDiffer {
                            first: hex(&other.document),
                            second: hex(hash),
                        });
                    }
                    // Only links that send one functional request together must agree.
                    let grouped = bus == new_bus
                        && functional_id != 0
                        && other.functional_id == functional_id;
                    if grouped && comparams(&other.link) != comparams(&link) {
                        return Err(PlanCheckRefusal::ComParamsDiffer {
                            first: hex(&other.document),
                            second: hex(hash),
                        });
                    }
                }
                links.push(DocumentLink {
                    document: *hash,
                    link,
                    functional_id,
                });
            }
            Err(error) => refused_links.push((*hash, error.to_string())),
        }
    }
    for link in links.iter().filter(|link| link.functional_id != 0) {
        let clash = links.iter().any(|other| {
            other.link.endpoint().bus == link.link.endpoint().bus && {
                let endpoint = other.link.endpoint();
                [endpoint.tx_id, endpoint.rx_id]
            }
            .contains(&link.functional_id)
        });
        if clash {
            return Err(PlanCheckRefusal::BadFunctionalId {
                document: hex(&link.document),
                functional_id: link.functional_id,
                why: "it equals a physical request or response identifier on the same bus",
            });
        }
    }
    let vin_reads = group_vin_reads(vin_sources, &links);
    let mut ecu_reads = group_ecu_reads(plan, &requests, &links, &refused_links);
    let field_rules: Vec<(String, FieldRule)> = plan
        .candidates
        .iter()
        .flat_map(|c| {
            c.field_rules
                .iter()
                .map(|rule| (c.id.clone(), rule.clone()))
        })
        .collect();
    let rule_fields = group_rule_fields(&field_rules, &field_checks, &mut ecu_reads)?;
    Ok(PlanLayout {
        links,
        refused_links,
        vin_reads,
        ecu_reads,
        field_rules,
        rule_fields,
    })
}

/// What the plan check requires of one field rule's source: its request builds without values,
/// its field is one a variant pattern could compare (ADR-306 item 5), and its expected value could
/// match some value of the field (`ExpectedKind::never_matches`: not empty, within what the
/// field's width holds, no longer than a fixed-length field, UTF-8 for text). The source's whole
/// request, the kind its field's value reads `expected` by and what it decodes to.
fn check_field_rule(
    variant: &EcuVariant<'_>,
    rule: &FieldRule,
) -> Result<(Vec<u8>, ExpectedKind, SourceType), PlanCheckRefusal> {
    let source = &rule.source;
    let refused = |why: String| PlanCheckRefusal::FieldSource {
        document: hex(&source.document),
        service: source.service,
        field: source.field,
        why,
    };
    let request = identification_request_of(variant, source.service)
        .map_err(|error| refused(error.to_string()))?;
    let field = variant
        .services()
        .into_iter()
        .flatten()
        .find(|service| service.id() == source.service)
        .and_then(|service| service.positive()?.fields())
        .and_then(|fields| fields.iter().find(|field| field.id() == source.field))
        .ok_or_else(|| PlanCheckRefusal::UnknownField {
            document: hex(&source.document),
            service: source.service,
            field: source.field,
        })?;
    let kind = ExpectedKind::of_field(&field).map_err(|reason| {
        refused(format!(
            "a field a variant pattern could not compare: {reason}"
        ))
    })?;
    if let Some(why) = kind.never_matches(&field, &rule.expected) {
        return Err(refused(why.to_owned()));
    }
    let fixed = (field.length_kind() == LengthKind::Fixed && field.bit_length() >= 1)
        .then(|| (field.kind(), field.bit_length()));
    let text = matches!(
        field.kind(),
        DataKind::Ascii | DataKind::Utf8 | DataKind::Unicode2
    );
    Ok((request, kind, SourceType { text, fixed }))
}

/// Joins each field rule's source to the read of its document's definition (ADR-403): the source
/// is a declaration of the request its service builds, in the link group that holds its document,
/// flagged as no pattern's when none names it; one rule field per (read, group, request,
/// component) holds the sources of its rules. `checks` gives each rule's request and kind, in the
/// order of `rules`. Refused when the sources of one rule field read their value by different
/// kinds.
fn group_rule_fields<L>(
    rules: &[(String, FieldRule)],
    checks: &[(Vec<u8>, ExpectedKind, SourceType)],
    reads: &mut [EcuReadPlan<L>],
) -> Result<Vec<RuleFieldPlan>, PlanCheckRefusal> {
    let mut fields: Vec<RuleFieldPlan> = Vec::new();
    for ((_, rule), (request, kind, source_type)) in rules.iter().zip(checks) {
        let source = rule.source;
        // The document is in exactly one group of one read (`validate`, `group_ecu_reads`).
        let Some((read, group)) = reads.iter().enumerate().find_map(|(read, planned)| {
            let group = planned
                .groups
                .iter()
                .position(|group| group.documents.contains(&source.document))?;
            Some((read, group))
        }) else {
            continue;
        };
        let requests = &mut reads[read].groups[group].requests;
        let at = requests
            .iter()
            .position(|known| known.request == *request)
            .unwrap_or_else(|| {
                requests.push(RequestPlan {
                    request: request.clone(),
                    declarations: Vec::new(),
                });
                requests.len() - 1
            });
        let declarations = &mut requests[at].declarations;
        if !declarations
            .iter()
            .any(|d| d.document == source.document && d.service == source.service)
        {
            declarations.push(Declaration {
                document: source.document,
                service: source.service,
                pattern: false,
            });
        }
        let known = fields.iter().position(|f| {
            f.read == read && f.group == group && f.request == at && f.component == rule.component
        });
        let field = match known {
            Some(known) => &mut fields[known],
            None => {
                fields.push(RuleFieldPlan {
                    read,
                    group,
                    request: at,
                    component: rule.component,
                    kind: *kind,
                    types: Vec::new(),
                    sources: Vec::new(),
                });
                fields.last_mut().expect("just pushed")
            }
        };
        if field.kind != *kind {
            return Err(PlanCheckRefusal::FieldSource {
                document: hex(&source.document),
                service: source.service,
                field: source.field,
                why: "sources of one component on one request decode to different kinds".to_owned(),
            });
        }
        if !field
            .types
            .iter()
            .all(|known| known.can_agree(*source_type))
        {
            return Err(PlanCheckRefusal::FieldSource {
                document: hex(&source.document),
                service: source.service,
                field: source.field,
                why: "sources of one component on one request cannot decode to one value (a text and bytes, or one data kind at two fixed lengths)"
                    .to_owned(),
            });
        }
        if !field.sources.contains(&source) {
            field.sources.push(source);
            field.types.push(*source_type);
        }
    }
    Ok(fields)
}

/// Groups the plan's definitions into ECU reads: per definition, in plan order, its documents in
/// their listed order by endpoint, and within an endpoint by ComParams other than the timings;
/// each group's link has the largest timings of its documents' links, and a request of equal
/// bytes is one request of the group for every declaration that builds it (ADR-401). The
/// documents whose link is refused form a read without an endpoint, a group each.
fn group_ecu_reads<L: PlanLink>(
    plan: &IdentificationPlan,
    requests: &[DocumentRequests],
    links: &[DocumentLink<L>],
    refused_links: &[(Sha256, String)],
) -> Vec<EcuReadPlan<L>> {
    let mut reads: Vec<EcuReadPlan<L>> = Vec::new();
    for definition in &plan.definitions {
        for (at, hash) in definition.documents.iter().enumerate() {
            // A document listed twice under one definition is read once.
            if definition.documents[..at].contains(hash) {
                continue;
            }
            let built = requests
                .iter()
                .find(|(known, _)| known == hash)
                .map_or(&[][..], |(_, built)| built.as_slice());
            let declared = links.iter().find(|l| l.document == *hash);
            let refused = refused_links.iter().any(|(document, _)| document == hash);
            let endpoint = match (declared, refused) {
                (Some(declared), _) => Some(declared.link.endpoint()),
                (None, true) => None,
                // `check_plan` puts every document in one of the two.
                (None, false) => continue,
            };
            let at = reads
                .iter()
                .position(|r| r.definition == definition.id && r.endpoint == endpoint)
                .unwrap_or_else(|| {
                    reads.push(EcuReadPlan {
                        definition: definition.id.clone(),
                        endpoint: endpoint.clone(),
                        groups: Vec::new(),
                    });
                    reads.len() - 1
                });
            let groups = &mut reads[at].groups;
            let non_timing = declared.map(|d| comparams(&d.link)).unwrap_or_default();
            let known =
                declared.and_then(|_| groups.iter().position(|g| g.non_timing == non_timing));
            let group = match (known, declared) {
                (Some(known), Some(declared)) => {
                    let group = &mut groups[known];
                    if let Some(link) = &mut group.link {
                        link.raise_timings(&declared.link);
                    }
                    group
                }
                _ => {
                    groups.push(LinkGroup {
                        link: declared.map(|d| d.link.clone()),
                        non_timing,
                        documents: Vec::new(),
                        requests: Vec::new(),
                    });
                    groups.last_mut().expect("just pushed")
                }
            };
            if !group.documents.contains(hash) {
                group.documents.push(*hash);
            }
            for (service, request) in built {
                match group.requests.iter_mut().find(|r| r.request == *request) {
                    Some(known) => known.declarations.push(Declaration {
                        document: *hash,
                        service: *service,
                        pattern: true,
                    }),
                    None => group.requests.push(RequestPlan {
                        request: request.clone(),
                        declarations: vec![Declaration {
                            document: *hash,
                            service: *service,
                            pattern: true,
                        }],
                    }),
                }
            }
        }
    }
    reads
}

/// Groups the VIN sources into reads: sources on one endpoint with equal ComParams other than the
/// timings and the same request share one read, whose link has the largest timings of theirs
/// (ADR-399 item 1). The reads are in the order their first source comes in the plan. Sources of
/// a document whose link is refused are grouped by document and request and never read.
fn group_vin_reads<L: PlanLink>(
    sources: Vec<(Source, ServiceField)>,
    links: &[DocumentLink<L>],
) -> Vec<VinReadPlan<L>> {
    let mut reads: Vec<VinReadPlan<L>> = Vec::new();
    for (source, field) in sources {
        let declared = links.iter().find(|l| l.document == source.document);
        let endpoint = declared.map(|d| d.link.endpoint());
        let non_timing = declared.map(|d| comparams(&d.link)).unwrap_or_default();
        let refused = declared.is_none().then_some(source.document);
        let known = reads.iter_mut().find(|read| {
            read.endpoint == endpoint
                && read.non_timing == non_timing
                && read.refused == refused
                && read.request == field.request
        });
        match (known, declared) {
            (Some(read), Some(declared)) => {
                if let Some(link) = &mut read.link {
                    link.raise_timings(&declared.link);
                }
                read.declarations.push((source, field));
            }
            (Some(read), None) => read.declarations.push((source, field)),
            (None, _) => reads.push(VinReadPlan {
                endpoint,
                link: declared.map(|d| d.link.clone()),
                non_timing,
                refused,
                request: field.request.clone(),
                declarations: vec![(source, field)],
            }),
        }
    }
    reads
}

/// Whether the request of declared service `service` is in its layer's read-only set
/// (ADR-327 item 1). A variant whose protocols name no layer the agent has a list for judges
/// nothing read-only, as [`ApplicationLayer::of_job`] does.
fn check_read_only(
    hash: &Sha256,
    variant: &EcuVariant<'_>,
    service: u32,
) -> Result<(), PlanCheckRefusal> {
    let allowed = ApplicationLayer::of_job(Some(variant))
        .zip(declared_sid(variant, service))
        .is_some_and(|(layer, sid)| layer.read_only_services().contains(&sid));
    allowed
        .then_some(())
        .ok_or_else(|| PlanCheckRefusal::NotReadOnly {
            document: hex(hash),
            service,
        })
}

/// The timing ComParams that a link keeps in its params (the three it models as fields,
/// `CP_P2Max`, `CP_P2Star` and `CP_RC78CompletionTimeout`, are timings too). This is the
/// repository's own list of the timings the repository deals with (ADR-395 item 6); a name that is
/// not on it counts as a non-timing ComParam, which the links of a group must agree on.
const TIMING_PARAMS: [&str; 8] = [
    "CP_P2Min",
    "CP_P3Func",
    "CP_As",
    "CP_Ar",
    "CP_Bs",
    "CP_Br",
    "CP_Cr",
    "CP_Cs",
];

/// Whether `name` is one of the timing ComParams a link keeps in its params.
pub fn is_timing(name: &str) -> bool {
    TIMING_PARAMS.iter().any(|t| t.eq_ignore_ascii_case(name))
}

/// A link's ComParams other than the timings, by lowercase name, in a fixed order.
pub fn comparams<L: PlanLink>(link: &L) -> Vec<(String, u32)> {
    let mut params: Vec<_> = link
        .params()
        .iter()
        .filter(|(name, _)| !is_timing(name))
        .map(|(name, value)| (name.to_ascii_lowercase(), *value))
        .collect();
    params.sort();
    params
}
