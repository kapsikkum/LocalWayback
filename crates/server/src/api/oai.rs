//! OAI-PMH 2.0 endpoint at `GET /oai`.
//!
//! This is a public metadata-only interface. It deliberately uses
//! [`Access::PUBLIC`] with the *listed* rule, so private, unlisted, embargoed
//! and taken-down rows are indistinguishable from missing rows.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use localwayback_app::AppState;
use localwayback_core::ids::now_ms;
use localwayback_core::repos::collections;
use localwayback_core::repos::items::{self, ItemRecord};
use localwayback_core::repos::tags;
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime, Time};

const OAI_NS: &str = "http://www.openarchives.org/OAI/2.0/";
const OAI_SCHEMA: &str = "http://www.openarchives.org/OAI/2.0/OAI-PMH.xsd";
const OAI_DC_NS: &str = "http://www.openarchives.org/OAI/2.0/oai_dc/";
const DC_NS: &str = "http://purl.org/dc/elements/1.1/";
const LW_NS: &str = "https://localwayback.local/ns/1.0";
const PAGE_SIZE: i64 = 100;

const KNOWN_ARGS: &[&str] = &[
    "verb",
    "identifier",
    "metadataPrefix",
    "from",
    "until",
    "set",
    "resumptionToken",
];

struct OaiError {
    code: &'static str,
    message: String,
}

impl OaiError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub async fn handle(State(state): State<Arc<AppState>>, RawQuery(raw): RawQuery) -> Response {
    let mut args = match parse_query(raw.as_deref()) {
        Ok(args) => args,
        Err(message) => {
            return error_response(&state, "badArgument", &message, &BTreeMap::new());
        }
    };
    let verb = args.get("verb").cloned().unwrap_or_default();
    if verb.is_empty() {
        return error_response(&state, "badVerb", "the verb argument is required", &args);
    }
    if !matches!(
        verb.as_str(),
        "Identify"
            | "ListSets"
            | "ListMetadataFormats"
            | "ListIdentifiers"
            | "ListRecords"
            | "GetRecord"
    ) {
        args.remove("verb");
        return error_response(&state, "badVerb", "unknown OAI-PMH verb", &args);
    }
    if let Some(unknown) = args.keys().find(|key| !KNOWN_ARGS.contains(&key.as_str())) {
        return error_response(
            &state,
            "badArgument",
            &format!("unknown argument {unknown:?}"),
            &args,
        );
    }

    let result = match verb.as_str() {
        "Identify" => identify(&state, &args).await,
        "ListSets" => list_sets(&state, &args).await,
        "ListMetadataFormats" => list_metadata_formats(&state, &args).await,
        "ListIdentifiers" => list_records(&state, &args, true).await,
        "ListRecords" => list_records(&state, &args, false).await,
        "GetRecord" => get_record(&state, &args).await,
        _ => unreachable!("verb checked above"),
    };
    match result {
        Ok((body, _token)) => envelope(&state, &args, &body),
        Err(err) => error_response(&state, err.code, &err.message, &args),
    }
}

fn parse_query(raw: Option<&str>) -> Result<BTreeMap<String, String>, String> {
    let mut args = BTreeMap::new();
    for pair in raw.unwrap_or_default().split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let key = percent_decode(key)?;
        let value = percent_decode(value)?;
        if key.is_empty() {
            return Err("empty argument name".to_string());
        }
        if args.insert(key.clone(), value).is_some() {
            return Err(format!("duplicate argument {key:?}"));
        }
    }
    Ok(args)
}

fn percent_decode(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return Err("invalid percent-encoding".to_string());
                }
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                    .map_err(|_| "invalid percent-encoding".to_string())?;
                let byte = u8::from_str_radix(hex, 16)
                    .map_err(|_| "invalid percent-encoding".to_string())?;
                out.push(byte);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| "argument is not valid UTF-8".to_string())
}

async fn identify(
    state: &AppState,
    args: &BTreeMap<String, String>,
) -> Result<(String, String), OaiError> {
    if args.len() > 1 {
        return Err(bad_argument("Identify takes no arguments"));
    }
    let base = base_url(state);
    let earliest = items::oai_earliest(&state.pool).await.map_err(internal)?;
    let earliest = earliest
        .map(datestamp)
        .unwrap_or_else(|| datestamp(now_ms()));
    let body = format!(
        "<Identify>\
         <repositoryName>LocalWayback</repositoryName>\
         <baseURL>{base}</baseURL>\
         <protocolVersion>2.0</protocolVersion>\
         {}\
         <earliestDatestamp>{earliest}</earliestDatestamp>\
         <deletedRecord>no</deletedRecord>\
         <granularity>YYYY-MM-DDThh:mm:ssZ</granularity>\
         <description><oai-identifier xmlns=\"http://www.openarchives.org/OAI/2.0/oai-identifier\" \
         schemaLocation=\"http://www.openarchives.org/OAI/2.0/oai-identifier.xsd\">\
         <scheme>oai</scheme><repositoryIdentifier>localwayback</repositoryIdentifier>\
         <delimiter>:</delimiter><sampleIdentifier>oai:localwayback:item-id</sampleIdentifier>\
         </oai-identifier></description>\
         </Identify>",
        admin_email_xml(state)
    );
    Ok((body, String::new()))
}

async fn list_sets(
    state: &AppState,
    args: &BTreeMap<String, String>,
) -> Result<(String, String), OaiError> {
    if args.contains_key("resumptionToken") || args.contains_key("set") {
        return Err(bad_argument("ListSets does not take that argument"));
    }
    if args.len() > 1 {
        return Err(bad_argument("ListSets takes no arguments"));
    }
    let rows = collections::list(&state.pool).await.map_err(internal)?;
    let mut body = String::from("<ListSets>");
    for collection in rows.into_iter().filter(|row| row.visibility == "public") {
        body.push_str("<set><setSpec>");
        body.push_str(&escape(&collection.slug));
        body.push_str("</setSpec><setName>");
        body.push_str(&escape(&collection.name));
        body.push_str("</setName>");
        if let Some(description) = collection.description.as_deref() {
            body.push_str("<setDescription><oai_dc:dc xmlns:oai_dc=\"");
            body.push_str(OAI_DC_NS);
            body.push_str("\" xmlns:dc=\"");
            body.push_str(DC_NS);
            body.push_str("\"><dc:description>");
            body.push_str(&escape(description));
            body.push_str("</dc:description></oai_dc:dc></setDescription>");
        }
        body.push_str("</set>");
    }
    body.push_str("</ListSets>");
    Ok((body, String::new()))
}

async fn list_metadata_formats(
    state: &AppState,
    args: &BTreeMap<String, String>,
) -> Result<(String, String), OaiError> {
    if let Some(identifier) = args.get("identifier") {
        let id = item_id(identifier);
        if items::oai_get(&state.pool, &id)
            .await
            .map_err(internal)?
            .is_none()
        {
            return Err(OaiError::new(
                "idDoesNotExist",
                "no public item has that identifier",
            ));
        }
    }
    if args.len() > 1 && !args.contains_key("identifier") {
        return Err(bad_argument("unexpected argument"));
    }
    let body = "<ListMetadataFormats>\
        <metadataFormat><metadataPrefix>oai_dc</metadataPrefix>\
        <schema>http://www.openarchives.org/OAI/2.0/oai_dc.xsd</schema>\
        <metadataNamespace>http://www.openarchives.org/OAI/2.0/oai_dc/</metadataNamespace>\
        </metadataFormat>\
        <metadataFormat><metadataPrefix>localwayback</metadataPrefix>\
        <schema>https://localwayback.local/schema/localwayback-v1.xsd</schema>\
        <metadataNamespace>https://localwayback.local/ns/1.0</metadataNamespace>\
        </metadataFormat>\
        </ListMetadataFormats>";
    Ok((body.to_string(), String::new()))
}

async fn get_record(
    state: &AppState,
    args: &BTreeMap<String, String>,
) -> Result<(String, String), OaiError> {
    let identifier = args
        .get("identifier")
        .ok_or_else(|| bad_argument("GetRecord requires an identifier"))?;
    let prefix = args
        .get("metadataPrefix")
        .ok_or_else(|| bad_argument("GetRecord requires metadataPrefix"))?;
    validate_prefix(prefix)?;
    if args.contains_key("resumptionToken")
        || args.contains_key("from")
        || args.contains_key("until")
    {
        return Err(bad_argument("GetRecord does not take that argument"));
    }
    let id = item_id(identifier);
    let item = items::oai_get(&state.pool, &id)
        .await
        .map_err(internal)?
        .ok_or_else(|| OaiError::new("idDoesNotExist", "no public item has that identifier"))?;
    let record = record_xml(state, &item, prefix).await?;
    Ok((format!("<GetRecord>{record}</GetRecord>"), String::new()))
}

async fn list_records(
    state: &AppState,
    args: &BTreeMap<String, String>,
    identifiers_only: bool,
) -> Result<(String, String), OaiError> {
    let verb = if identifiers_only {
        "ListIdentifiers"
    } else {
        "ListRecords"
    };
    let (prefix, from, until, set_id, offset, cursor) =
        if let Some(token) = args.get("resumptionToken") {
            if args
                .keys()
                .any(|key| key != "verb" && key != "resumptionToken")
            {
                return Err(bad_argument(
                    "a resumptionToken request may not repeat query arguments",
                ));
            }
            let token = decode_token(token)?;
            // The token is not signed, so a forged one must not reach a set
            // that `ListSets` would not offer.
            if let Some(set) = token.set.as_deref() {
                let public = collections::get(&state.pool, set)
                    .await
                    .map_err(internal)?
                    .is_some_and(|row| row.visibility == "public");
                if !public {
                    return Err(bad_argument("malformed resumptionToken"));
                }
            }
            if !matches!(token.prefix.as_str(), "oai_dc" | "localwayback") {
                return Err(bad_argument("malformed resumptionToken"));
            }
            (
                token.prefix,
                token.from,
                token.until,
                token.set,
                token.offset,
                Some((token.last_created, token.last_id)),
            )
        } else {
            let prefix = args
                .get("metadataPrefix")
                .ok_or_else(|| bad_argument(format!("{verb} requires metadataPrefix")))?;
            validate_prefix(prefix)?;
            let from = args
                .get("from")
                .map(|value| parse_bound(value, false))
                .transpose()?;
            let until = args
                .get("until")
                .map(|value| parse_bound(value, true))
                .transpose()?;
            if let (Some(from), Some(until)) = (&from, &until) {
                if from.day_only != until.day_only {
                    return Err(bad_argument(
                        "from and until must use the same granularity",
                    ));
                }
                if from.ms > until.ms {
                    return Err(bad_argument("from is later than until"));
                }
            }
            let from = from.map(|bound| bound.ms);
            let until = until.map(|bound| bound.ms);
            let set_id = resolve_set(state, args.get("set")).await?;
            (prefix.clone(), from, until, set_id, 0i64, None)
        };

    let total = items::oai_count(&state.pool, from, until, set_id.as_deref())
        .await
        .map_err(internal)?;
    let rows = items::oai_page(
        &state.pool,
        from,
        until,
        set_id.as_deref(),
        cursor,
        PAGE_SIZE,
    )
    .await
    .map_err(internal)?;

    let mut body = format!("<{verb}>");
    for item in &rows {
        if identifiers_only {
            body.push_str(&header_xml(state, item).await?);
        } else {
            body.push_str(&record_xml(state, item, &prefix).await?);
        }
    }
    let delivered = offset.saturating_add(i64::try_from(rows.len()).unwrap_or(0));
    let mut next_token = String::new();
    if delivered < total
        && let Some(last) = rows.last()
    {
        next_token = encode_token(&TokenState {
            offset: delivered,
            last_created: last.created_at,
            last_id: last.id.clone(),
            from,
            until,
            set: set_id,
            prefix,
        })?;
        body.push_str(&format!(
            "<resumptionToken completeListSize=\"{total}\" cursor=\"{offset}\">{}</resumptionToken>",
            escape(&next_token)
        ));
    }
    body.push_str(&format!("</{verb}>"));
    Ok((body, next_token))
}

async fn resolve_set(state: &AppState, set: Option<&String>) -> Result<Option<String>, OaiError> {
    let Some(slug) = set
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    let Some(collection) = collections::get_by_slug(&state.pool, slug)
        .await
        .map_err(internal)?
    else {
        return Err(bad_argument("unknown set"));
    };
    if collection.visibility != "public" {
        return Err(bad_argument("unknown set"));
    }
    Ok(Some(collection.id))
}

fn validate_prefix(prefix: &str) -> Result<(), OaiError> {
    match prefix {
        "oai_dc" | "localwayback" => Ok(()),
        _ => Err(OaiError::new(
            "cannotDisseminateFormat",
            "this endpoint serves oai_dc and localwayback",
        )),
    }
}

/// A parsed `from`/`until` bound in epoch milliseconds.
struct Bound {
    ms: i64,
    day_only: bool,
}

/// `YYYY-MM-DD` means the whole UTC day (midnight start for `from`, the last
/// millisecond for `until`). A full RFC 3339 date-time is exact: `from` is the
/// first instant, and `until` is inclusive of the whole named second when no
/// fraction is given (datestamps are second-granular), else exact to the
/// millisecond. Nothing is truncated to the day.
fn parse_bound(value: &str, end: bool) -> Result<Bound, OaiError> {
    const MESSAGE: &str = "from/until must be YYYY-MM-DD or an RFC 3339 date-time";
    let value = value.trim();
    if value.len() == 10 {
        let date = Date::parse(value, format_description!("[year]-[month]-[day]"))
            .map_err(|_| bad_argument(MESSAGE))?;
        let start = OffsetDateTime::new_utc(date, Time::MIDNIGHT)
            .unix_timestamp()
            .saturating_mul(1000);
        let ms = if end {
            let next = date.next_day().unwrap_or(date);
            OffsetDateTime::new_utc(next, Time::MIDNIGHT)
                .unix_timestamp()
                .saturating_mul(1000)
                .saturating_sub(1)
        } else {
            start
        };
        return Ok(Bound { ms, day_only: true });
    }
    let moment = OffsetDateTime::parse(value, &Rfc3339).map_err(|_| bad_argument(MESSAGE))?;
    let nanos = moment.unix_timestamp_nanos();
    let ms = if end {
        if moment.nanosecond() == 0 {
            moment
                .unix_timestamp()
                .saturating_mul(1000)
                .saturating_add(999)
        } else {
            nanos.div_euclid(1_000_000) as i64
        }
    } else {
        (nanos + 999_999).div_euclid(1_000_000) as i64
    };
    Ok(Bound {
        ms,
        day_only: false,
    })
}

async fn header_xml(state: &AppState, item: &ItemRecord) -> Result<String, OaiError> {
    let mut xml = String::from("<header><identifier>");
    xml.push_str(&escape(&identifier(item)));
    xml.push_str("</identifier><datestamp>");
    xml.push_str(&datestamp(item.created_at));
    xml.push_str("</datestamp>");
    for set in collections::for_item(&state.pool, &item.id)
        .await
        .map_err(internal)?
    {
        if set.visibility != "public" {
            continue;
        }
        xml.push_str("<setSpec>");
        xml.push_str(&escape(&set.slug));
        xml.push_str("</setSpec>");
    }
    xml.push_str("</header>");
    Ok(xml)
}

async fn record_xml(state: &AppState, item: &ItemRecord, prefix: &str) -> Result<String, OaiError> {
    let header = header_xml(state, item).await?;
    let metadata = match prefix {
        "oai_dc" => dublin_core(state, item).await?,
        "localwayback" => localwayback_json(state, item).await?,
        _ => {
            return Err(OaiError::new(
                "cannotDisseminateFormat",
                "unsupported prefix",
            ));
        }
    };
    Ok(format!(
        "<record>{header}<metadata>{metadata}</metadata></record>"
    ))
}

async fn dublin_core(state: &AppState, item: &ItemRecord) -> Result<String, OaiError> {
    let mut xml = format!("<oai_dc:dc xmlns:oai_dc=\"{OAI_DC_NS}\" xmlns:dc=\"{DC_NS}\">");
    xml.push_str("<dc:title>");
    xml.push_str(&escape(&item.title));
    xml.push_str("</dc:title>");
    if let Some(description) = item.description.as_deref() {
        xml.push_str("<dc:description>");
        xml.push_str(&escape(description));
        xml.push_str("</dc:description>");
    }
    xml.push_str("<dc:creator>LocalWayback</dc:creator>");
    xml.push_str("<dc:identifier>");
    xml.push_str(&escape(&identifier(item)));
    xml.push_str("</dc:identifier>");
    xml.push_str("<dc:date>");
    xml.push_str(&localwayback_core::notify::rfc3339(item.created_at));
    xml.push_str("</dc:date>");
    if let Some(mime) = item.mime.as_deref().or(item.mime_claimed.as_deref()) {
        xml.push_str("<dc:format>");
        xml.push_str(&escape(mime));
        xml.push_str("</dc:format>");
    }
    if let Some(kind) = item.media_kind.as_deref() {
        xml.push_str("<dc:type>");
        xml.push_str(&escape(kind));
        xml.push_str("</dc:type>");
    }
    xml.push_str("<dc:source>");
    xml.push_str(&escape(&item.origin));
    xml.push_str("</dc:source>");
    for tag in tags::for_item(&state.pool, &item.id)
        .await
        .map_err(internal)?
    {
        xml.push_str("<dc:subject>");
        xml.push_str(&escape(&tag_label(&tag)));
        xml.push_str("</dc:subject>");
    }
    xml.push_str("<dc:rights>public</dc:rights></oai_dc:dc>");
    Ok(xml)
}

async fn localwayback_json(state: &AppState, item: &ItemRecord) -> Result<String, OaiError> {
    let tags: Vec<String> = tags::for_item(&state.pool, &item.id)
        .await
        .map_err(internal)?
        .iter()
        .map(tag_label)
        .collect();
    let value = json!({
        "id": item.id,
        "title": item.title,
        "origin": item.origin,
        "mime": item.mime.clone().or_else(|| item.mime_claimed.clone()),
        "bytes": item.size_bytes,
        "created": localwayback_core::notify::rfc3339(item.created_at),
        "visibility": item.visibility,
        "tags": tags,
    });
    Ok(format!(
        "<localwayback:record xmlns:localwayback=\"{LW_NS}\">{}</localwayback:record>",
        escape(&value.to_string())
    ))
}

fn tag_label(tag: &tags::TagRecord) -> String {
    if tag.namespace.is_empty() {
        tag.value.clone()
    } else {
        format!("{}:{}", tag.namespace, tag.value)
    }
}

fn identifier(item: &ItemRecord) -> String {
    format!("oai:localwayback:{}", item.id)
}

fn item_id(identifier: &str) -> String {
    identifier
        .strip_prefix("oai:localwayback:")
        .unwrap_or(identifier)
        .to_string()
}

/// Datestamps are advertised as `YYYY-MM-DDThh:mm:ssZ`, so drop the millis.
fn datestamp(ms: i64) -> String {
    localwayback_core::notify::rfc3339(ms - ms.rem_euclid(1000))
}

fn base_url(state: &AppState) -> String {
    state.config.oai.endpoint_url(&state.config.server.base_url)
}

/// `<adminEmail>` from `oai.admin_email`; an empty setting omits the element.
fn admin_email_xml(state: &AppState) -> String {
    state
        .config
        .oai
        .admin_email()
        .map(|email| format!("<adminEmail>{}</adminEmail>", escape(email)))
        .unwrap_or_default()
}

fn envelope(state: &AppState, args: &BTreeMap<String, String>, body: &str) -> Response {
    let request = request_element(args, &base_url(state));
    xml_response(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <OAI-PMH xmlns=\"{OAI_NS}\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
         xsi:schemaLocation=\"{OAI_NS} {OAI_SCHEMA}\">\
         <responseDate>{}</responseDate>{request}{body}</OAI-PMH>",
        localwayback_core::notify::rfc3339(now_ms())
    ))
}

fn error_response(
    state: &AppState,
    code: &'static str,
    message: &str,
    args: &BTreeMap<String, String>,
) -> Response {
    let request = request_element(args, &base_url(state));
    xml_response(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <OAI-PMH xmlns=\"{OAI_NS}\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" \
         xsi:schemaLocation=\"{OAI_NS} {OAI_SCHEMA}\">\
         <responseDate>{}</responseDate>{request}\
         <error code=\"{}\">{}</error></OAI-PMH>",
        localwayback_core::notify::rfc3339(now_ms()),
        escape(code),
        escape(message)
    ))
}

fn request_element(args: &BTreeMap<String, String>, base: &str) -> String {
    let mut attrs = String::new();
    for (key, value) in args {
        if key == "verb" {
            continue;
        }
        attrs.push(' ');
        attrs.push_str(key);
        attrs.push_str("=\"");
        attrs.push_str(&escape(value));
        attrs.push('"');
    }
    if let Some(verb) = args.get("verb") {
        let mut with_verb = format!(" verb=\"{}\"", escape(verb));
        with_verb.push_str(&attrs);
        format!("<request{with_verb}>{}</request>", escape(base))
    } else {
        format!("<request{attrs}>{}</request>", escape(base))
    }
}

fn xml_response(body: String) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/xml; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

/// Escape text for XML 1.0. Characters the format cannot carry (most C0
/// controls, U+FFFE/U+FFFF) are dropped: one title containing U+0001 must not
/// make the whole harvest response ill-formed.
fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(character),
            other if (other as u32) < 0x20 || matches!(other, '\u{fffe}' | '\u{ffff}') => {}
            other => out.push(other),
        }
    }
    out
}

fn bad_argument(message: impl Into<String>) -> OaiError {
    OaiError::new("badArgument", message)
}

fn internal(err: impl std::fmt::Display) -> OaiError {
    tracing::error!(error = %err, "OAI-PMH query failed");
    OaiError::new(
        "internalError",
        "the repository could not answer this request",
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenState {
    offset: i64,
    last_created: i64,
    last_id: String,
    from: Option<i64>,
    until: Option<i64>,
    set: Option<String>,
    prefix: String,
}

fn encode_token(state: &TokenState) -> Result<String, OaiError> {
    let json = serde_json::to_vec(state)
        .map_err(|err| internal(format!("token serialisation failed: {err}")))?;
    let mut token = String::from("v1.");
    for byte in json {
        use std::fmt::Write;
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

fn decode_token(token: &str) -> Result<TokenState, OaiError> {
    let Some(hex) = token.strip_prefix("v1.") else {
        return Err(bad_argument("malformed resumptionToken"));
    };
    if !hex.len().is_multiple_of(2) {
        return Err(bad_argument("malformed resumptionToken"));
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    let chars = hex.as_bytes();
    let mut index = 0;
    while index < chars.len() {
        let pair = std::str::from_utf8(&chars[index..index + 2])
            .map_err(|_| bad_argument("malformed resumptionToken"))?;
        let byte =
            u8::from_str_radix(pair, 16).map_err(|_| bad_argument("malformed resumptionToken"))?;
        bytes.push(byte);
        index += 2;
    }
    serde_json::from_slice(&bytes).map_err(|_| bad_argument("malformed resumptionToken"))
}
