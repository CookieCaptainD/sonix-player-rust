//! Smart playlists (Navidrome's `.nsp`, with the proxy's audiobook and
//! podcast fields) evaluated again on the player, so that "unplayed" or "in
//! progress" follow what was heard offline before the next sync.
//!
//! A port of simple-media-proxy's `smp-smartplaylist` crate onto
//! [`crate::core::json`]: same fields, operators, case-insensitive text,
//! missing values sorting first. The crate itself is not used: it pulls
//! serde_json (and serde, itoa, ryu, memchr) into a crate that has no
//! dependencies at all, and the player needs one thing it does not have:
//!
//! * [`Value::Unknown`]: a field the player cannot know (the proxy sends no
//!   "loved", "date added" or bit rate, and of "last played" only what the
//!   player heard itself). A rule on it holds: the proxy checked it when it
//!   chose the items, and the player knows nothing newer.
//!
//! The player evaluates over the proxy's own result (the items it chose for
//! the playlist), so it only drops and reorders: `offset` and `limit` were
//! applied by the proxy over the whole library and are not applied again
//! beyond the limit as a cap. A sort that needs a field the player does not
//! know, or `random`, keeps the proxy's order.

use crate::core::json::{Doc, TokId, Type};
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Str,
    Num,
    Bool,
    Date,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    Title,
    Album,
    Artist,
    AlbumArtist,
    Genre,
    FilePath,
    FileType,
    TrackNumber,
    DiscNumber,
    Year,
    Duration,
    Size,
    BitRate,
    Loved,
    Rating,
    PlayCount,
    LastPlayed,
    DateAdded,
    Date,
    HasCoverArt,
    Author,
    Narrator,
    Series,
    SeriesIndex,
    Progress,
    Finished,
    InProgress,
    Kind,
}

/// Field names as rules and `sort` write them (lower case, no `_`).
pub const FIELDS: &[(&str, Field, FieldType)] = &[
    ("title", Field::Title, FieldType::Str),
    ("album", Field::Album, FieldType::Str),
    ("artist", Field::Artist, FieldType::Str),
    ("albumartist", Field::AlbumArtist, FieldType::Str),
    ("genre", Field::Genre, FieldType::Str),
    ("filepath", Field::FilePath, FieldType::Str),
    ("filetype", Field::FileType, FieldType::Str),
    ("tracknumber", Field::TrackNumber, FieldType::Num),
    ("discnumber", Field::DiscNumber, FieldType::Num),
    ("year", Field::Year, FieldType::Num),
    ("duration", Field::Duration, FieldType::Num),
    ("size", Field::Size, FieldType::Num),
    ("bitrate", Field::BitRate, FieldType::Num),
    ("loved", Field::Loved, FieldType::Bool),
    ("rating", Field::Rating, FieldType::Num),
    ("playcount", Field::PlayCount, FieldType::Num),
    ("lastplayed", Field::LastPlayed, FieldType::Date),
    ("dateadded", Field::DateAdded, FieldType::Date),
    ("date", Field::Date, FieldType::Date),
    ("releasedate", Field::Date, FieldType::Date),
    ("hascoverart", Field::HasCoverArt, FieldType::Bool),
    ("author", Field::Author, FieldType::Str),
    ("narrator", Field::Narrator, FieldType::Str),
    ("series", Field::Series, FieldType::Str),
    ("seriesindex", Field::SeriesIndex, FieldType::Num),
    ("progress", Field::Progress, FieldType::Num),
    ("finished", Field::Finished, FieldType::Bool),
    ("inprogress", Field::InProgress, FieldType::Bool),
    ("kind", Field::Kind, FieldType::Str),
];

impl Field {
    pub fn parse(name: &str) -> Option<(Field, FieldType)> {
        let n = name.to_ascii_lowercase().replace('_', "");
        FIELDS.iter().find(|(k, _, _)| *k == n).map(|(_, f, t)| (*f, *t))
    }
}

/// A field's value for one item. Dates are ms since the Unix epoch.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    None,
    /// The player cannot know it: rules on it hold.
    Unknown,
    Str(String),
    Num(f64),
    Bool(bool),
    Date(i64),
    /// A date at least this late, maybe later (the player saw a play; the
    /// proxy may know of a newer one): a rule holds unless even this date
    /// already rules it out. Not sorted by.
    DateAtLeast(i64),
}

impl Value {
    pub fn opt_str(s: Option<&str>) -> Value {
        s.filter(|s| !s.is_empty()).map_or(Value::None, |s| Value::Str(s.to_string()))
    }

    pub fn opt_num(n: Option<i64>) -> Value {
        n.map_or(Value::None, |n| Value::Num(n as f64))
    }
}

pub trait Fields {
    fn field(&self, field: Field) -> Value;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Is,
    IsNot,
    Gt,
    Lt,
    Contains,
    NotContains,
    StartsWith,
    EndsWith,
    InTheRange,
    Before,
    After,
    InTheLast,
    NotInTheLast,
}

const OPS: &[(&str, Op)] = &[
    ("is", Op::Is),
    ("isnot", Op::IsNot),
    ("gt", Op::Gt),
    ("lt", Op::Lt),
    ("contains", Op::Contains),
    ("notcontains", Op::NotContains),
    ("startswith", Op::StartsWith),
    ("endswith", Op::EndsWith),
    ("intherange", Op::InTheRange),
    ("before", Op::Before),
    ("after", Op::After),
    ("inthelast", Op::InTheLast),
    ("notinthelast", Op::NotInTheLast),
];

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    All(Vec<Expr>),
    Any(Vec<Expr>),
    Cond { op: Op, field: Field, args: Vec<Value> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Field(Field),
    Random,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SmartPlaylist {
    pub rules: Expr,
    /// (key, descending) in priority order.
    pub sort: Vec<(SortKey, bool)>,
    pub limit: Option<usize>,
}

pub const DAY_MS: i64 = 86_400_000;

impl SmartPlaylist {
    /// The definition's JSON; Err with the reason when the player cannot
    /// read it (it then keeps the proxy's list).
    pub fn parse(json: &str) -> Result<SmartPlaylist, String> {
        let d = Doc::parse(json).ok_or("invalid JSON")?;
        let r = d.root();
        if d.ty(r) != Some(Type::Object) {
            return Err("a smart playlist must be a JSON object".into());
        }
        let rules = match (d.get(r, "all"), d.get(r, "any")) {
            (Some(a), None) => Expr::All(parse_list(&d, a)?),
            (None, Some(a)) => Expr::Any(parse_list(&d, a)?),
            (Some(_), Some(_)) => return Err("both \"all\" and \"any\" at the top level".into()),
            (None, None) => return Err("missing \"all\" or \"any\"".into()),
        };
        let mut sort = Vec::new();
        if let Some(s) = d.get(r, "sort") {
            let s = d.str(s).ok_or("\"sort\" must be a string")?;
            for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let (desc, name) = match part.as_bytes()[0] {
                    b'-' => (true, &part[1..]),
                    b'+' => (false, &part[1..]),
                    _ => (false, part),
                };
                let key = if name.eq_ignore_ascii_case("random") {
                    SortKey::Random
                } else {
                    SortKey::Field(Field::parse(name).ok_or_else(|| format!("unknown sort field \"{name}\""))?.0)
                };
                sort.push((key, desc));
            }
        }
        match d.get(r, "order").and_then(|t| d.str(t)).map(|o| o.to_ascii_lowercase()) {
            None => {}
            Some(o) if o == "asc" => {}
            Some(o) if o == "desc" => sort.iter_mut().for_each(|s| s.1 = !s.1),
            Some(o) => return Err(format!("\"order\" must be asc or desc, got \"{o}\"")),
        }
        let limit = match d.get(r, "limit") {
            None => None,
            Some(t) if d.ty(t) == Some(Type::Null) => None,
            Some(t) => Some(d.int(t).filter(|n| *n >= 0).ok_or("\"limit\" must be a non-negative number")? as usize).filter(|n| *n > 0),
        };
        Ok(SmartPlaylist { rules, sort, limit })
    }

    pub fn matches<T: Fields>(&self, item: &T, now_ms: i64) -> bool {
        eval(&self.rules, item, now_ms)
    }

    /// The indices of `items` (the proxy's list, in its order) that still
    /// match, re-sorted when every sort key is known for every match.
    pub fn evaluate<T: Fields>(&self, items: &[T], now_ms: i64) -> Vec<usize> {
        let hits: Vec<usize> = (0..items.len()).filter(|&i| eval(&self.rules, &items[i], now_ms)).collect();
        let fields: Option<Vec<(Field, bool)>> = self
            .sort
            .iter()
            .map(|(k, desc)| match k {
                SortKey::Field(f) => Some((*f, *desc)),
                SortKey::Random => None,
            })
            .collect();
        let mut out = hits;
        if let Some(fields) = fields.filter(|f| !f.is_empty()) {
            let keys: Vec<Vec<Value>> = out.iter().map(|&i| fields.iter().map(|(f, _)| items[i].field(*f)).collect()).collect();
            if keys.iter().flatten().all(|v| !matches!(v, Value::Unknown | Value::DateAtLeast(_))) {
                let mut order: Vec<usize> = (0..out.len()).collect();
                // Stable: ties keep the proxy's order.
                order.sort_by(|&a, &b| {
                    for (n, (_, desc)) in fields.iter().enumerate() {
                        let o = sort_cmp(&keys[a][n], &keys[b][n]);
                        let o = if *desc { o.reverse() } else { o };
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    Ordering::Equal
                });
                out = order.into_iter().map(|k| out[k]).collect();
            }
        }
        out.truncate(self.limit.unwrap_or(usize::MAX));
        out
    }
}

fn parse_list(d: &Doc, t: TokId) -> Result<Vec<Expr>, String> {
    if d.ty(t) != Some(Type::Array) {
        return Err("\"all\" / \"any\" must be a list of rules".into());
    }
    d.items(t).map(|e| parse_expr(d, e)).collect()
}

/// The one (key, value) of a rule object.
fn single(d: &Doc, t: TokId) -> Result<(String, TokId), String> {
    let mut m = d.members(t);
    match (m.next(), m.next()) {
        (Some((k, v)), None) => Ok((d.str(k).unwrap_or_default(), v)),
        _ => Err("each rule must have exactly one key".into()),
    }
}

fn parse_expr(d: &Doc, t: TokId) -> Result<Expr, String> {
    if d.ty(t) != Some(Type::Object) {
        return Err("a rule must be an object".into());
    }
    // The long form protocol.md writes: {"field": "lastplayed",
    // "operator": "notInTheLast", "value": 1}.
    if let (Some(f), Some(o)) = (d.get(t, "field"), d.get(t, "operator")) {
        let (Some(fname), Some(op_name)) = (d.str(f), d.str(o)) else {
            return Err("\"field\" and \"operator\" must be text".into());
        };
        let arg = d.get(t, "value").ok_or_else(|| format!("\"{op_name}\" on \"{fname}\": missing \"value\""))?;
        return cond_expr(d, &op_name, &fname, arg);
    }
    let (op_name, body) = single(d, t)?;
    match op_name.as_str() {
        "all" => return Ok(Expr::All(parse_list(d, body)?)),
        "any" => return Ok(Expr::Any(parse_list(d, body)?)),
        _ => {}
    }
    operator(&op_name)?;
    if d.ty(body) != Some(Type::Object) {
        return Err(format!("\"{op_name}\" expects {{\"field\": value}}"));
    }
    let (fname, arg) = single(d, body)?;
    cond_expr(d, &op_name, &fname, arg)
}

fn operator(op_name: &str) -> Result<Op, String> {
    let lower = op_name.to_ascii_lowercase();
    if lower == "inplaylist" || lower == "notinplaylist" {
        return Err(format!("operator \"{op_name}\" is not supported"));
    }
    OPS.iter().find(|(n, _)| *n == lower).map(|(_, o)| *o).ok_or_else(|| format!("unknown operator \"{op_name}\""))
}

/// One condition: operator, field and its argument.
fn cond_expr(d: &Doc, op_name: &str, fname: &str, arg: TokId) -> Result<Expr, String> {
    let op = operator(op_name)?;
    let (field, ft) = Field::parse(fname).ok_or_else(|| format!("unknown field \"{fname}\""))?;
    let bad = |what: &str| format!("\"{op_name}\" on \"{fname}\": {what}");
    let one = |ft: FieldType| arg_value(d, arg, ft).map(|v| vec![v]).ok_or_else(|| bad("wrong value type"));
    let args = match op {
        Op::Is | Op::IsNot => one(ft)?,
        Op::Gt | Op::Lt => {
            if !matches!(ft, FieldType::Num | FieldType::Date) {
                return Err(bad("needs a number or date field"));
            }
            one(ft)?
        }
        Op::Contains | Op::NotContains | Op::StartsWith | Op::EndsWith => {
            if ft != FieldType::Str {
                return Err(bad("needs a text field"));
            }
            one(ft)?
        }
        Op::InTheRange => {
            if !matches!(ft, FieldType::Num | FieldType::Date) {
                return Err(bad("needs a number or date field"));
            }
            if d.ty(arg) != Some(Type::Array) || d.len(arg) != 2 {
                return Err(bad("expects [from, to]"));
            }
            d.items(arg).map(|a| arg_value(d, a, ft).ok_or_else(|| bad("wrong value type"))).collect::<Result<_, _>>()?
        }
        Op::Before | Op::After => {
            if ft != FieldType::Date {
                return Err(bad("needs a date field"));
            }
            one(ft)?
        }
        Op::InTheLast | Op::NotInTheLast => {
            if ft != FieldType::Date {
                return Err(bad("needs a date field"));
            }
            one(FieldType::Num)?
        }
    };
    Ok(Expr::Cond { op, field, args })
}

fn arg_value(d: &Doc, v: TokId, ft: FieldType) -> Option<Value> {
    let ty = d.ty(v)?;
    match ft {
        FieldType::Str => match ty {
            Type::String => d.str(v).map(Value::Str),
            Type::Number => d.raw_json(v).map(|s| Value::Str(s.to_string())),
            _ => None,
        },
        FieldType::Num => match ty {
            Type::Number => d.float(v).map(Value::Num),
            Type::String => d.str(v)?.trim().parse().ok().map(Value::Num),
            _ => None,
        },
        FieldType::Bool => match ty {
            Type::Bool => d.bool(v).map(Value::Bool),
            Type::String => d.str(v)?.parse().ok().map(Value::Bool),
            _ => None,
        },
        FieldType::Date => match ty {
            Type::String => parse_date(&d.str(v)?).map(Value::Date),
            Type::Number => d.int(v).map(Value::Date),
            _ => None,
        },
    }
}

/// `YYYY-MM-DD` (anything after it ignored) -> ms at 00:00 UTC.
pub fn parse_date(s: &str) -> Option<i64> {
    let d = s.get(..10)?;
    let mut p = d.split('-');
    let y: i64 = p.next()?.parse().ok()?;
    let m: i64 = p.next()?.parse().ok()?;
    let day: i64 = p.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * DAY_MS)
}

fn eval<T: Fields>(e: &Expr, item: &T, now_ms: i64) -> bool {
    match e {
        Expr::All(v) => v.iter().all(|e| eval(e, item, now_ms)),
        Expr::Any(v) => v.iter().any(|e| eval(e, item, now_ms)),
        Expr::Cond { op, field, args } => cond(*op, &item.field(*field), args, now_ms),
    }
}

fn lower(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_lowercase()),
        _ => None,
    }
}

fn cond(op: Op, v: &Value, args: &[Value], now_ms: i64) -> bool {
    if *v == Value::Unknown {
        return true;
    }
    let a = &args[0];
    if let Value::DateAtLeast(t) = v {
        // Only a rule a later date cannot make true again is decided here.
        let d = Value::Date(*t);
        return match op {
            Op::Before | Op::Lt | Op::NotInTheLast => cond(op, &d, args, now_ms),
            Op::InTheRange => cmp(&d, &args[1]) != Some(Ordering::Greater),
            Op::Is => !matches!(a, Value::Date(y) if t.div_euclid(DAY_MS) > y.div_euclid(DAY_MS)),
            _ => true,
        };
    }
    match op {
        Op::Is => equal(v, a),
        Op::IsNot => !equal(v, a),
        Op::Gt => cmp(v, a) == Some(Ordering::Greater),
        Op::Lt => cmp(v, a) == Some(Ordering::Less),
        Op::Contains | Op::NotContains | Op::StartsWith | Op::EndsWith => {
            let (Some(s), Some(p)) = (lower(v), lower(a)) else {
                return op == Op::NotContains; // a missing value contains nothing
            };
            match op {
                Op::Contains => s.contains(&p),
                Op::NotContains => !s.contains(&p),
                Op::StartsWith => s.starts_with(&p),
                _ => s.ends_with(&p),
            }
        }
        Op::InTheRange => {
            matches!(cmp(v, a), Some(Ordering::Greater | Ordering::Equal)) && matches!(cmp(v, &args[1]), Some(Ordering::Less | Ordering::Equal))
        }
        Op::Before => cmp(v, a) == Some(Ordering::Less),
        Op::After => cmp(v, a) == Some(Ordering::Greater),
        Op::InTheLast | Op::NotInTheLast => {
            let days = if let Value::Num(n) = a { *n } else { 0.0 };
            let since = now_ms - (days * DAY_MS as f64) as i64;
            let recent = matches!(v, Value::Date(d) if *d >= since);
            if op == Op::InTheLast {
                recent
            } else {
                !recent
            }
        }
    }
}

fn equal(v: &Value, a: &Value) -> bool {
    match (v, a) {
        (Value::Str(x), Value::Str(y)) => x.to_lowercase() == y.to_lowercase(),
        (Value::Num(x), Value::Num(y)) => (x - y).abs() < 1e-9,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Date(x), Value::Date(y)) => x.div_euclid(DAY_MS) == y.div_euclid(DAY_MS),
        (Value::None, Value::Bool(false)) => true,
        _ => false,
    }
}

fn cmp(v: &Value, a: &Value) -> Option<Ordering> {
    match (v, a) {
        (Value::Num(x), Value::Num(y)) => x.partial_cmp(y),
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::Str(x), Value::Str(y)) => Some(x.to_lowercase().cmp(&y.to_lowercase())),
        _ => None,
    }
}

/// Missing values first (SQL NULLs), then by value. A total order: values of
/// another type than the field's compare equal.
fn sort_cmp(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::None, Value::None) => Ordering::Equal,
        (Value::None, _) => Ordering::Less,
        (_, Value::None) => Ordering::Greater,
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Num(x), Value::Num(y)) => x.total_cmp(y),
        _ => cmp(a, b).unwrap_or(Ordering::Equal),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        title: &'static str,
        year: i64,
        loved: Option<bool>,
        rating: i64,
        played: Option<i64>,
        genre: Option<&'static str>,
    }

    impl Fields for T {
        fn field(&self, f: Field) -> Value {
            match f {
                Field::Title => Value::Str(self.title.into()),
                Field::Year => Value::Num(self.year as f64),
                Field::Loved => self.loved.map_or(Value::Unknown, Value::Bool),
                Field::Rating => Value::Num(self.rating as f64),
                Field::LastPlayed => self.played.map_or(Value::None, Value::Date),
                Field::Genre => Value::opt_str(self.genre),
                _ => Value::None,
            }
        }
    }

    const NOW: i64 = 1_767_225_600_000; // 2026-01-01

    fn lib() -> Vec<T> {
        vec![
            T { title: "Take On Me", year: 1985, loved: Some(true), rating: 0, played: Some(NOW - 2 * DAY_MS), genre: Some("Synth-Pop") },
            T { title: "Africa", year: 1982, loved: Some(false), rating: 5, played: None, genre: Some("Rock") },
            T { title: "Hurt", year: 2002, loved: Some(true), rating: 4, played: Some(NOW - 90 * DAY_MS), genre: None },
            T { title: "Alone", year: 1987, loved: Some(false), rating: 2, played: None, genre: Some("rock") },
        ]
    }

    fn titles(json: &str) -> Vec<&'static str> {
        let l = lib();
        SmartPlaylist::parse(json).unwrap().evaluate(&l, NOW).into_iter().map(|i| l[i].title).collect()
    }

    /// The crate's own cases give the same answers here.
    #[test]
    fn same_results_as_the_proxy_crate() {
        assert_eq!(
            titles(r#"{"name":"80s","all":[{"any":[{"is":{"loved":true}},{"gt":{"rating":3}}]},{"inTheRange":{"year":[1981,1990]}}],"sort":"year","order":"desc","limit":10}"#),
            ["Take On Me", "Africa"]
        );
        assert_eq!(titles(r#"{"all":[{"is":{"genre":"ROCK"}}],"sort":"-rating"}"#), ["Africa", "Alone"]);
        assert_eq!(titles(r#"{"any":[{"startsWith":{"title":"a"}}],"sort":"title"}"#), ["Africa", "Alone"]);
        assert_eq!(titles(r#"{"all":[{"inTheLast":{"lastPlayed":30}}]}"#), ["Take On Me"]);
        assert_eq!(titles(r#"{"all":[{"notInTheLast":{"lastplayed":30}}],"sort":"title"}"#), ["Africa", "Alone", "Hurt"]);
        assert_eq!(titles(r#"{"all":[{"before":{"lastplayed":"2025-12-01"}}]}"#), ["Hurt"]);
        assert_eq!(titles(r#"{"all":[{"notContains":{"genre":"pop"}}],"sort":"title","limit":2}"#), ["Africa", "Alone"]);
    }

    #[test]
    fn unknown_fields_trust_the_proxy() {
        let mut l = lib();
        l[1].loved = None; // Africa: the player does not know
        let p = SmartPlaylist::parse(r#"{"all":[{"is":{"loved":true}}],"sort":"loved"}"#).unwrap();
        let got: Vec<_> = p.evaluate(&l, NOW).into_iter().map(|i| l[i].title).collect();
        assert_eq!(got, ["Take On Me", "Africa", "Hurt"], "kept, and the proxy's order stays when a sort key is unknown");
        let p = SmartPlaylist::parse(r#"{"all":[],"sort":"random,title"}"#).unwrap();
        assert_eq!(p.evaluate(&l, NOW), [0, 1, 2, 3], "random keeps the proxy's order");
    }

    #[test]
    fn a_play_heard_on_the_player_is_only_a_lower_bound() {
        let at = |rule: &str, t: i64| cond_of(rule, Value::DateAtLeast(t));
        // Heard 2 days ago: maybe even later on the server.
        let two = NOW - 2 * DAY_MS;
        assert!(at(r#"{"inTheLast":{"lastplayed":7}}"#, two));
        assert!(!at(r#"{"notInTheLast":{"lastplayed":7}}"#, two), "a later play cannot make it old again");
        assert!(!at(r#"{"before":{"lastplayed":"2025-12-01"}}"#, two));
        assert!(!at(r#"{"inTheRange":{"lastplayed":["2025-01-01","2025-12-01"]}}"#, two));
        // Heard 90 days ago: the server may know of a play since.
        let old = NOW - 90 * DAY_MS;
        assert!(at(r#"{"inTheLast":{"lastplayed":7}}"#, old), "the proxy's list decides");
        assert!(at(r#"{"notInTheLast":{"lastplayed":7}}"#, old));
        assert!(at(r#"{"after":{"lastplayed":"2025-12-31"}}"#, old));
        assert!(at(r#"{"is":{"lastplayed":"2025-12-31"}}"#, old));
        assert!(!at(r#"{"is":{"lastplayed":"2025-06-01"}}"#, old));
    }

    #[test]
    fn the_long_rule_form_of_the_protocol_reads_the_same() {
        let long = SmartPlaylist::parse(r#"{"all":[{"field":"lastplayed","operator":"notInTheLast","value":1}],"sort":"-playcount"}"#).unwrap();
        let short = SmartPlaylist::parse(r#"{"all":[{"notInTheLast":{"lastplayed":1}}],"sort":"-playcount"}"#).unwrap();
        assert_eq!(long, short);
        assert!(cond_of(r#"{"field":"lastplayed","operator":"notInTheLast","value":1}"#, Value::DateAtLeast(NOW - 2 * DAY_MS)));
        assert!(!cond_of(r#"{"field":"lastplayed","operator":"notInTheLast","value":1}"#, Value::DateAtLeast(NOW - 60_000)), "just played: out");
        let e = SmartPlaylist::parse(r#"{"all":[{"field":"year","operator":"gt"}]}"#).unwrap_err();
        assert!(e.contains("missing \"value\""), "{e}");
    }

    fn cond_of(rule: &str, v: Value) -> bool {
        struct One(Value);
        impl Fields for One {
            fn field(&self, _: Field) -> Value {
                self.0.clone()
            }
        }
        let p = SmartPlaylist::parse(&format!(r#"{{"all":[{rule}]}}"#)).unwrap();
        p.evaluate(&[One(v)], NOW) == [0]
    }

    #[test]
    fn errors_are_reported_not_panicked() {
        for (json, msg) in [
            (r#"{"all":[{"is":{"colour":"red"}}]}"#, "unknown field \"colour\""),
            (r#"{"all":[{"near":{"year":1}}]}"#, "unknown operator \"near\""),
            (r#"{"all":[{"contains":{"year":1}}]}"#, "needs a text field"),
            (r#"{"all":[{"inPlaylist":{"id":"x"}}]}"#, "not supported"),
            (r#"{"sort":"year"}"#, "missing \"all\" or \"any\""),
            (r#"{"all":[],"sort":"colour"}"#, "unknown sort field"),
            (r#"{"all":[{"inTheRange":{"year":[1]}}]}"#, "expects [from, to]"),
            ("[1,2", "invalid JSON"),
        ] {
            let e = SmartPlaylist::parse(json).unwrap_err();
            assert!(e.contains(msg), "{json}: {e}");
        }
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2026-01-01T10:00:00Z"), Some(NOW));
        assert_eq!(parse_date("2026-13-01"), None);
    }
}
