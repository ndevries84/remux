//! Moonfin poster badges: the pure rule engine.
//!
//! A port of Moonbase's shared `PosterBadges` library (`PosterBadgeRules.cs`,
//! `PosterBadgePresets.cs`, `PosterBadgeVersions.cs`, `PosterBadgeTest.cs`).
//! The admin writes rules (a label plus conditions on an item's file path and
//! media tracks, or a built-in preset); [`matching_badges`] works out which
//! labels one item gets and [`rules_version`] fingerprints the whole setup so
//! clients know when to drop their cached labels.
//!
//! Everything here is a pure function over the stored media tracks
//! (`MediaStream`); the routes live in `moonfin_poster_badges_api`.
//!
//! Deliberate differences from Moonbase, all forced by the language:
//!
//! * "matches" patterns use Rust's `regex` crate, which is linear time (so
//!   Moonbase's per-pattern timeout has no equivalent) but has no look-around
//!   or back-references. A pattern that does not compile fails its condition,
//!   exactly like any other unusable pattern.
//! * Track properties are read through [`track_property`], which spells out
//!   the Jellyfin `MediaStream` property names Moonbase reads by reflection.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, OnceLock},
};

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use std::str::FromStr;
use strum_macros::{Display, EnumString};

use crate::api::{MediaStream, MediaStreamType, VideoRange};

/// Moonbase's `PosterBadgeMatcher.Version` for no rules and the default look
/// (FNV-1a over the default look): what a server with poster badges
/// unconfigured reports. Pinned by a test.
pub(crate) const EMPTY_VERSION: &str = "9fe99efaf6d4c4c5";

// ---------------------------------------------------------------------------
// Stored configuration (admin rules and look)
// ---------------------------------------------------------------------------

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn default_color() -> String {
    "#2563EB".to_string()
}

fn default_true() -> bool {
    true
}

/// A label the admin wants on posters, shown when every condition holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Rule {
    #[serde(deserialize_with = "null_as_default")]
    pub label: String,
    #[serde(
        deserialize_with = "color_or_default",
        serialize_with = "serialize_string"
    )]
    pub color: String,
    #[serde(deserialize_with = "enabled_or_default")]
    pub enabled: bool,
    /// A built-in label's id such as "4k"; its detection replaces the
    /// conditions.
    pub preset: Option<String>,
    #[serde(deserialize_with = "null_as_default")]
    pub conditions: Vec<Condition>,
    pub style: Option<String>,
    pub text_color: Option<String>,
    pub opacity: Option<i32>,
    pub size: Option<String>,
    pub corner: Option<String>,
    pub shape: Option<String>,
    pub icon: Option<String>,
    /// Server user ids allowed to see the label. Empty means everyone.
    #[serde(deserialize_with = "null_as_default")]
    pub user_ids: Vec<String>,
    /// "tv", "desktop" or "mobile". Empty means every device.
    #[serde(deserialize_with = "null_as_default")]
    pub profiles: Vec<String>,
}

fn serialize_string<S: serde::Serializer>(v: &String, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(v)
}

fn color_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(default_color))
}

fn enabled_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<bool>::deserialize(d)?.unwrap_or(true))
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            label: String::new(),
            color: default_color(),
            enabled: default_true(),
            preset: None,
            conditions: Vec::new(),
            style: None,
            text_color: None,
            opacity: None,
            size: None,
            corner: None,
            shape: None,
            icon: None,
            user_ids: Vec::new(),
            profiles: Vec::new(),
        }
    }
}

/// One test on an item's file, such as "an audio track's title matches VFQ".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Condition {
    /// "Path", a track type and property ("Audio.Title", "Video.Height"), or
    /// a track type and "Count" / "LanguageCount".
    #[serde(deserialize_with = "field_or_default")]
    pub field: String,
    /// "any", "none" or "every".
    #[serde(rename = "match", deserialize_with = "match_or_default")]
    pub match_mode: String,
    /// Text: is, contains, oneOf, matches. Numbers: is, atLeast, moreThan,
    /// atMost, lessThan. Legacy: notMatches.
    #[serde(deserialize_with = "operator_or_default")]
    pub operator: String,
    #[serde(deserialize_with = "null_as_default")]
    pub value: String,
}

fn field_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "Path".to_string()))
}

fn match_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "any".to_string()))
}

fn operator_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "contains".to_string()))
}

impl Default for Condition {
    fn default() -> Self {
        Self {
            field: "Path".to_string(),
            match_mode: "any".to_string(),
            operator: "contains".to_string(),
            value: String::new(),
        }
    }
}

/// The look a label gets when its rule leaves a setting empty.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Defaults {
    #[serde(deserialize_with = "style_or_default")]
    pub style: String,
    pub opacity: i32,
    #[serde(deserialize_with = "size_or_default")]
    pub size: String,
    #[serde(deserialize_with = "corner_or_default")]
    pub corner: String,
    #[serde(deserialize_with = "shape_or_default")]
    pub shape: String,
    /// The most labels a client stacks in one corner.
    pub max_per_corner: i32,
}

fn style_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "solid".to_string()))
}

fn size_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "medium".to_string()))
}

fn corner_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "topLeft".to_string()))
}

fn shape_or_default<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(d)?.unwrap_or_else(|| "rounded".to_string()))
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            style: "solid".to_string(),
            opacity: 100,
            size: "medium".to_string(),
            corner: "topLeft".to_string(),
            shape: "rounded".to_string(),
            max_per_corner: 2,
        }
    }
}

impl Defaults {
    /// The cap clients apply per corner; never below one.
    pub fn max_per_corner(&self) -> i32 {
        self.max_per_corner
            .max(1)
    }
}

/// Everything the admin configures: the rules in order, and the default look.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Config {
    #[serde(deserialize_with = "null_as_default")]
    pub rules: Vec<Rule>,
    pub defaults: Defaults,
}

/// Lowercases the first letter of every object key, recursively, so a body
/// written with Moonbase's PascalCase names (`UserIds`, `ItemId`) reads the
/// same as one in camelCase.
pub(crate) fn camel_case_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let mut chars = key.chars();
                    let key = match chars.next() {
                        Some(first) => first
                            .to_lowercase()
                            .chain(chars)
                            .collect(),
                        None => key,
                    };
                    (key, camel_case_keys(value))
                })
                .collect::<Map<_, _>>(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(camel_case_keys)
                .collect(),
        ),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// The look: fixed sets as enums
// ---------------------------------------------------------------------------

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Display, EnumString, Serialize,
)]
#[strum(ascii_case_insensitive, serialize_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub(crate) enum BadgeStyle {
    #[default]
    Solid,
    Glass,
    Outline,
    Dark,
    Light,
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Display, EnumString, Serialize,
)]
#[strum(ascii_case_insensitive, serialize_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub(crate) enum BadgeSize {
    Small,
    #[default]
    Medium,
    Large,
    #[strum(serialize = "xlarge")]
    #[serde(rename = "xlarge")]
    XLarge,
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Display, EnumString, Serialize,
)]
#[strum(ascii_case_insensitive, serialize_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub(crate) enum BadgeCorner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Display, EnumString, Serialize,
)]
#[strum(ascii_case_insensitive, serialize_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub(crate) enum BadgeShape {
    #[default]
    Rounded,
    Pill,
    Square,
}

/// Which tracks of a type must pass a condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumString)]
#[strum(ascii_case_insensitive)]
enum MatchMode {
    Any,
    #[strum(serialize = "none")]
    Without,
    Every,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumString)]
#[strum(ascii_case_insensitive, serialize_all = "camelCase")]
enum Operator {
    Is,
    Contains,
    OneOf,
    Matches,
    AtLeast,
    MoreThan,
    AtMost,
    LessThan,
    /// The first version's "does not match": read as "none" and "matches".
    NotMatches,
}

impl Operator {
    fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::AtLeast | Self::MoreThan | Self::AtMost | Self::LessThan
        )
    }
}

/// The first of `value`, then `fallback`, that names a variant; otherwise
/// the default variant.
fn pick<T: FromStr + Default>(value: Option<&str>, fallback: &str) -> T {
    value
        .map(str::trim)
        .and_then(|v| {
            v.parse()
                .ok()
        })
        .or_else(|| {
            fallback
                .trim()
                .parse()
                .ok()
        })
        .unwrap_or_default()
}

/// What a client draws for one matched rule, every default filled in.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Badge {
    pub label: String,
    pub color: String,
    /// Empty when the client picks it.
    pub text_color: String,
    pub style: BadgeStyle,
    pub opacity: i32,
    pub size: BadgeSize,
    pub corner: BadgeCorner,
    pub shape: BadgeShape,
    /// Empty for none.
    pub icon: String,
}

// ---------------------------------------------------------------------------
// Icons and flags
// ---------------------------------------------------------------------------

const BASE_ICONS: &[&str] = &[
    "contrast",
    "hdr_on",
    "high_quality",
    "movie",
    "theaters",
    "aspect_ratio",
    "surround_sound",
    "speaker",
    "graphic_eq",
    "album",
    "translate",
    "subtitles",
    "record_voice_over",
    "star",
    "check_circle",
];

/// Country and region flag codes (`flag-xx`), from the flag-icons set that
/// Moonbase bundles.
#[rustfmt::skip]
const FLAG_CODES: &[&str] = &[
    "ad", "ae", "af", "ag", "ai", "al", "am", "ao", "aq", "ar", "arab",
    "as", "at", "au", "aw", "ax", "az", "ba", "bb", "bd", "be", "bf", "bg", "bh",
    "bi", "bj", "bl", "bm", "bn", "bo", "bq", "br", "bs", "bt", "bv", "bw", "by",
    "bz", "ca", "cc", "cd", "cefta", "cf", "cg", "ch", "ci", "ck", "cl", "cm", "cn",
    "co", "cp", "cr", "cu", "cv", "cw", "cx", "cy", "cz", "de", "dg", "dj", "dk",
    "dm", "do", "dz", "eac", "ec", "ee", "eg", "eh", "er", "es", "es-ct", "es-ga",
    "es-pv", "et", "eu", "fi", "fj", "fk", "fm", "fo", "fr", "ga", "gb", "gb-eng",
    "gb-nir", "gb-sct", "gb-wls", "gd", "ge", "gf", "gg", "gh", "gi", "gl", "gm",
    "gn", "gp", "gq", "gr", "gs", "gt", "gu", "gw", "gy", "hk", "hm", "hn", "hr",
    "ht", "hu", "ic", "id", "ie", "il", "im", "in", "io", "iq", "ir", "is", "it",
    "je", "jm", "jo", "jp", "ke", "kg", "kh", "ki", "km", "kn", "kp", "kr", "kw",
    "ky", "kz", "la", "lb", "lc", "li", "lk", "lr", "ls", "lt", "lu", "lv", "ly",
    "ma", "mc", "md", "me", "mf", "mg", "mh", "mk", "ml", "mm", "mn", "mo", "mp",
    "mq", "mr", "ms", "mt", "mu", "mv", "mw", "mx", "my", "mz", "na", "nc", "ne",
    "nf", "ng", "ni", "nl", "no", "np", "nr", "nu", "nz", "om", "pa", "pc", "pe",
    "pf", "pg", "ph", "pk", "pl", "pm", "pn", "pr", "ps", "pt", "pw", "py", "qa",
    "re", "ro", "rs", "ru", "rw", "sa", "sb", "sc", "sd", "se", "sg", "sh", "sh-ac",
    "sh-hl", "sh-ta", "si", "sj", "sk", "sl", "sm", "sn", "so", "sr", "ss", "st",
    "sv", "sx", "sy", "sz", "tc", "td", "tf", "tg", "th", "tj", "tk", "tl", "tm",
    "tn", "to", "tr", "tt", "tv", "tw", "tz", "ua", "ug", "um", "un", "us", "uy",
    "uz", "va", "vc", "ve", "vg", "vi", "vn", "vu", "wf", "ws", "xk", "ye", "yt",
    "za", "zm", "zw",
];

/// The rule's icon when it is one clients know, in its canonical spelling.
fn icon_of(rule: &Rule) -> Option<String> {
    let wanted = rule
        .icon
        .as_deref()?
        .trim()
        .to_lowercase();
    if let Some(base) = BASE_ICONS
        .iter()
        .find(|i| **i == wanted)
    {
        return Some((*base).to_string());
    }
    let code = wanted.strip_prefix("flag-")?;
    FLAG_CODES
        .contains(&code)
        .then(|| format!("flag-{code}"))
}

/// What makes two labels the same, so it shows once: the text, or the icon
/// for a label that has none. `None` for a label with neither.
pub(crate) fn shown_key(rule: &Rule) -> Option<String> {
    let label = rule
        .label
        .trim();
    if !label.is_empty() {
        return Some(label.to_string());
    }
    icon_of(rule).map(|icon| format!("icon:{icon}"))
}

fn hex(value: Option<&str>) -> Option<String> {
    let v = value?.trim();
    let digits = v.strip_prefix('#')?;
    (digits.len() == 6
        && digits
            .bytes()
            .all(|b| b.is_ascii_hexdigit()))
    .then(|| v.to_ascii_uppercase())
}

fn resolve(rule: &Rule, label: &str, defaults: &Defaults) -> Badge {
    Badge {
        label: label.to_string(),
        color: hex(Some(&rule.color)).unwrap_or_else(default_color),
        text_color: hex(rule
            .text_color
            .as_deref())
        .unwrap_or_default(),
        style: pick(
            rule.style
                .as_deref(),
            &defaults.style,
        ),
        opacity: rule
            .opacity
            .unwrap_or(defaults.opacity)
            .clamp(10, 100),
        size: pick(
            rule.size
                .as_deref(),
            &defaults.size,
        ),
        corner: pick(
            rule.corner
                .as_deref(),
            &defaults.corner,
        ),
        shape: pick(
            rule.shape
                .as_deref(),
            &defaults.shape,
        ),
        icon: icon_of(rule).unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// Version fingerprint
// ---------------------------------------------------------------------------

/// A short fingerprint of the rules and the defaults, byte for byte what
/// Moonbase's `PosterBadgeMatcher.Version` computes: FNV-1a (64 bit) over the
/// UTF-16 code units of every setting, each followed by U+001F, with U+001E
/// after each rule.
pub(crate) fn rules_version(config: &Config) -> String {
    let mut text = String::new();
    let mut add = |value: &str| {
        text.push_str(value);
        text.push('\u{1f}');
    };
    let defaults = &config.defaults;
    add(&defaults.style);
    add(&defaults
        .opacity
        .to_string());
    add(&defaults.size);
    add(&defaults.corner);
    add(&defaults.shape);
    add(&defaults
        .max_per_corner
        .to_string());

    let mut out = String::new();
    out.push_str(&text);
    for rule in &config.rules {
        let mut part = String::new();
        let mut add = |value: &str| {
            part.push_str(value);
            part.push('\u{1f}');
        };
        let flag = |b: bool| if b { "True" } else { "False" };
        add(&rule.label);
        add(&rule.color);
        add(flag(rule.enabled));
        add(rule
            .preset
            .as_deref()
            .unwrap_or(""));
        add(rule
            .text_color
            .as_deref()
            .unwrap_or(""));
        add(rule
            .style
            .as_deref()
            .unwrap_or(""));
        add(&rule
            .opacity
            .map(|o| o.to_string())
            .unwrap_or_default());
        add(rule
            .size
            .as_deref()
            .unwrap_or(""));
        add(rule
            .corner
            .as_deref()
            .unwrap_or(""));
        add(rule
            .shape
            .as_deref()
            .unwrap_or(""));
        add(rule
            .icon
            .as_deref()
            .unwrap_or(""));
        add(&rule
            .user_ids
            .join(","));
        add(&rule
            .profiles
            .join(","));
        for condition in &rule.conditions {
            add(&condition.field);
            add(&condition.match_mode);
            add(&condition.operator);
            add(&condition.value);
        }
        out.push_str(&part);
        out.push('\u{1e}');
    }

    let mut hash: u64 = 14695981039346656037;
    for unit in out.encode_utf16() {
        hash = (hash ^ u64::from(unit)).wrapping_mul(1099511628211);
    }
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// Viewer filter
// ---------------------------------------------------------------------------

fn parse_guid(id: &str) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(id.trim()).ok()
}

/// The rules one viewer gets: enabled, with something to draw, and not
/// limited to other users or devices. A client that does not say its device
/// only gets the rules shown on every device.
pub(crate) fn rules_for_viewer<'a>(
    rules: &'a [Rule],
    user_id: Option<uuid::Uuid>,
    profile: Option<&str>,
) -> Vec<&'a Rule> {
    let profile = profile.map(str::trim);
    rules
        .iter()
        .filter(|rule| rule.enabled && shown_key(rule).is_some())
        .filter(|rule| {
            rule.user_ids
                .is_empty()
                || user_id.is_some_and(|viewer| {
                    rule.user_ids
                        .iter()
                        .any(|id| parse_guid(id) == Some(viewer))
                })
        })
        .filter(|rule| {
            rule.profiles
                .is_empty()
                || profile.is_some_and(|wanted| {
                    rule.profiles
                        .iter()
                        .any(|p| {
                            p.trim()
                                .eq_ignore_ascii_case(wanted)
                        })
                })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Matching
// ---------------------------------------------------------------------------

/// The badges for one item, in rule order. `tracks` is `None` when the media
/// info was never read: a condition on tracks then fails, so "no French
/// audio" never labels a file nobody looked inside.
pub(crate) fn matching_badges(
    rules: &[&Rule],
    path: Option<&str>,
    tracks: Option<&[MediaStream]>,
    defaults: &Defaults,
) -> Vec<Badge> {
    let mut badges = Vec::new();
    let mut shown: HashSet<String> = HashSet::new();
    // Worked out on the first preset rule only, since most items meet several.
    let mut presets: Option<HashSet<&'static str>> = None;

    for rule in rules {
        let Some(key) = shown_key(rule) else { continue };
        if !rule.enabled || shown.contains(&key.to_lowercase()) {
            continue;
        }
        let holds = if rule
            .preset
            .as_deref()
            .is_some_and(|p| {
                !p.trim()
                    .is_empty()
            }) {
            let found = presets
                .get_or_insert_with(|| detect_presets(path, tracks.unwrap_or(&[])));
            found.contains(
                rule.preset
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
            )
        } else {
            // A rule with no conditions would badge every poster on the server.
            !rule
                .conditions
                .is_empty()
                && rule
                    .conditions
                    .iter()
                    .all(|c| condition_holds(c, path, tracks))
        };
        if holds {
            shown.insert(key.to_lowercase());
            badges.push(resolve(
                rule,
                rule.label
                    .trim(),
                defaults,
            ));
        }
    }
    badges
}

/// How one rule fared on a file, for the admin page's test.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuleResult {
    pub index: usize,
    /// "shown", "off", "noText", "notMet" or "sameText".
    pub outcome: &'static str,
    /// Whether each condition held, in order. Empty for a built-in label.
    pub conditions: Vec<bool>,
}

/// Explains the rules on one file: which labels show, and why the others
/// do not.
pub(crate) fn explain(
    rules: &[Rule],
    path: Option<&str>,
    tracks: Option<&[MediaStream]>,
) -> Vec<RuleResult> {
    let presets = detect_presets(path, tracks.unwrap_or(&[]));
    let mut shown: HashSet<String> = HashSet::new();
    rules
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            let mut conditions = Vec::new();
            let holds = if rule
                .preset
                .as_deref()
                .is_some_and(|p| {
                    !p.trim()
                        .is_empty()
                }) {
                presets.contains(
                    rule.preset
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .to_lowercase()
                        .as_str(),
                )
            } else {
                conditions = rule
                    .conditions
                    .iter()
                    .map(|c| condition_holds(c, path, tracks))
                    .collect();
                !conditions.is_empty()
                    && conditions
                        .iter()
                        .all(|c| *c)
            };
            let key = shown_key(rule);
            let outcome = if !rule.enabled {
                "off"
            } else if key.is_none() {
                "noText"
            } else if !holds {
                "notMet"
            } else if !shown.insert(
                key.unwrap_or_default()
                    .to_lowercase(),
            ) {
                "sameText"
            } else {
                "shown"
            };
            RuleResult {
                index,
                outcome,
                conditions,
            }
        })
        .collect()
}

/// The track properties a condition can read, plus a few that help explain
/// them.
const DESCRIBED_PROPERTIES: &[&str] = &[
    "Language",
    "Title",
    "Codec",
    "Profile",
    "Channels",
    "Width",
    "Height",
    "VideoRangeType",
    "VideoRange",
    "IsDefault",
    "IsForced",
];

/// Each track's type and the values the conditions read, leaving out empty
/// ones.
pub(crate) fn describe_tracks(tracks: &[MediaStream]) -> Vec<Value> {
    tracks
        .iter()
        .map(|track| {
            let mut row = Map::new();
            row.insert(
                "Type".to_string(),
                json!(track_type_name(track).unwrap_or_default()),
            );
            for name in DESCRIBED_PROPERTIES {
                if let Some(Some(text)) = track_property(track, name)
                    && !text.is_empty()
                {
                    row.insert((*name).to_string(), json!(text));
                }
            }
            Value::Object(row)
        })
        .collect()
}

const TRACK_TYPES: &[&str] = &[
    "Audio",
    "Video",
    "Subtitle",
    "EmbeddedImage",
    "Data",
    "Attachment",
    "Lyric",
];

fn track_type_name(track: &MediaStream) -> Option<&'static str> {
    track
        .type_
        .map(|t| match t {
            MediaStreamType::Audio => "Audio",
            MediaStreamType::Video => "Video",
            MediaStreamType::Subtitle => "Subtitle",
            MediaStreamType::EmbeddedImage => "EmbeddedImage",
            MediaStreamType::Data => "Data",
            MediaStreamType::Lyric => "Lyric",
        })
}

fn bool_text(value: bool) -> String {
    if value { "True" } else { "False" }.to_string()
}

/// A track property by its Jellyfin `MediaStream` name, as the invariant
/// string Moonbase's reflection read produces. `None` for a name that is not
/// a property (a typo, which fails the condition); `Some(None)` for a
/// property with no value.
pub(crate) fn track_property(
    track: &MediaStream,
    name: &str,
) -> Option<Option<String>> {
    fn opt<T: ToString>(v: &Option<T>) -> Option<String> {
        v.as_ref()
            .map(|v| v.to_string())
    }
    Some(match name {
        "Type" => track_type_name(track).map(str::to_string),
        "Codec" => track
            .codec
            .clone(),
        "CodecTag" => track
            .codec_tag
            .clone(),
        "CodecTimeBase" => track
            .codec_time_base
            .clone(),
        "Language" => track
            .language
            .clone(),
        "Title" => track
            .title
            .clone(),
        "DisplayTitle" => track
            .display_title
            .clone(),
        "Comment" => track
            .comment
            .clone(),
        "Profile" => track
            .profile
            .clone(),
        "ChannelLayout" => track
            .channel_layout
            .clone(),
        "AspectRatio" => track
            .aspect_ratio
            .clone(),
        "PixelFormat" => track
            .pixel_format
            .clone(),
        "ColorSpace" => track
            .color_space
            .clone(),
        "ColorTransfer" => track
            .color_transfer
            .clone(),
        "ColorPrimaries" => track
            .color_primaries
            .clone(),
        "ColorRange" => track
            .color_range
            .clone(),
        "TimeBase" => track
            .time_base
            .clone(),
        "NalLengthSize" => track
            .nal_length_size
            .clone(),
        "Path" => track
            .path
            .clone(),
        "VideoDoViTitle" => track
            .video_do_vi_title
            .clone(),
        "Channels" => opt(&track.channels),
        "Width" => opt(&track.width),
        "Height" => opt(&track.height),
        "BitRate" => opt(&track.bit_rate),
        "BitDepth" => opt(&track.bit_depth),
        "SampleRate" => opt(&track.sample_rate),
        "RefFrames" => opt(&track.ref_frames),
        "Rotation" => opt(&track.rotation),
        "PacketLength" => opt(&track.packet_length),
        "Score" => opt(&track.score),
        "Level" => opt(&track.level),
        "AverageFrameRate" => opt(&track.average_frame_rate),
        "RealFrameRate" => opt(&track.real_frame_rate),
        "ReferenceFrameRate" => opt(&track.reference_frame_rate),
        "DvVersionMajor" => opt(&track.dv_version_major),
        "DvVersionMinor" => opt(&track.dv_version_minor),
        "DvProfile" => opt(&track.dv_profile),
        "DvLevel" => opt(&track.dv_level),
        "RpuPresentFlag" => opt(&track.rpu_present_flag),
        "ElPresentFlag" => opt(&track.el_present_flag),
        "BlPresentFlag" => opt(&track.bl_present_flag),
        "DvBlSignalCompatibilityId" => opt(&track.dv_bl_signal_compatibility_id),
        "Index" => Some(
            track
                .index
                .to_string(),
        ),
        "IsDefault" => Some(bool_text(
            track
                .is_default
                .unwrap_or(false),
        )),
        "IsForced" => Some(bool_text(track.is_forced)),
        "IsExternal" => Some(bool_text(track.is_external)),
        "IsHearingImpaired" => Some(bool_text(track.is_hearing_impaired)),
        "IsInterlaced" => Some(bool_text(track.is_interlaced)),
        "IsAVC" => track
            .is_avc
            .map(bool_text),
        "IsAnamorphic" => track
            .is_anamorphic
            .map(bool_text),
        "IsTextSubtitleStream" => Some(bool_text(
            track.type_ == Some(MediaStreamType::Subtitle)
                && track.is_text_subtitle_stream(),
        )),
        "AudioSpatialFormat" => Some(
            track
                .audio_spatial_format
                .clone()
                .unwrap_or_else(|| "None".to_string()),
        ),
        "VideoRange" => Some(
            match track
                .video_range
                .unwrap_or(VideoRange::Other)
            {
                VideoRange::Other => "Unknown",
                VideoRange::Sdr => "SDR",
                VideoRange::Hdr => "HDR",
            }
            .to_string(),
        ),
        "VideoRangeType" => Some(
            track
                .video_range_type
                .map_or("Unknown", |t| t.as_str())
                .to_string(),
        ),
        _ => return None,
    })
}

/// Whether one condition holds for the file.
pub(crate) fn condition_holds(
    condition: &Condition,
    path: Option<&str>,
    tracks: Option<&[MediaStream]>,
) -> bool {
    let field = condition
        .field
        .trim();
    if field.is_empty() {
        return false;
    }
    let mut mode = condition
        .match_mode
        .trim()
        .parse::<MatchMode>()
        .unwrap_or(MatchMode::Any);
    // An operator Moonbase does not know fails the condition, like a blank value.
    let Ok(mut op) = condition
        .operator
        .trim()
        .parse::<Operator>()
    else {
        return false;
    };
    if op == Operator::NotMatches {
        op = Operator::Matches;
        mode = MatchMode::Without;
    }
    // A blank value, a pattern that does not compile or a number that is not
    // one fails the whole condition, so a typo never reads as "no track has it".
    if !usable(op, &condition.value) {
        return false;
    }
    let Some(values) = values_of(field, path, tracks) else {
        return false;
    };
    let passing = values
        .iter()
        .filter(|value| passes(op, &condition.value, value.as_deref()))
        .count();
    match mode {
        MatchMode::Without => passing == 0,
        // A file with no track of that type does not pass "every audio track is French".
        MatchMode::Every => !values.is_empty() && passing == values.len(),
        MatchMode::Any => passing > 0,
    }
}

fn usable(op: Operator, target: &str) -> bool {
    if target
        .trim()
        .is_empty()
    {
        return false;
    }
    match op {
        Operator::Matches => regex_for(target).is_some(),
        op if op.is_numeric() => number(target).is_some(),
        _ => true,
    }
}

fn number(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
}

fn passes(op: Operator, target: &str, value: Option<&str>) -> bool {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return false;
    };
    if op.is_numeric() {
        let (Some(n), Some(threshold)) = (number(value), number(target)) else {
            return false;
        };
        return match op {
            Operator::AtLeast => n >= threshold,
            Operator::MoreThan => n > threshold,
            Operator::AtMost => n <= threshold,
            _ => n < threshold,
        };
    }
    match op {
        Operator::Is => same_value(value, target),
        Operator::Contains => value
            .to_lowercase()
            .contains(
                &target
                    .trim()
                    .to_lowercase(),
            ),
        Operator::OneOf => target
            .split(',')
            .any(|option| {
                !option
                    .trim()
                    .is_empty()
                    && same_value(value, option)
            }),
        _ => regex_for(target).is_some_and(|re| re.is_match(value)),
    }
}

/// Numbers compare as numbers, so "6" is "6.0". Text ignores case.
fn same_value(value: &str, target: &str) -> bool {
    match (number(value), number(target)) {
        (Some(a), Some(b)) => a == b,
        _ => {
            value
                .trim()
                .to_lowercase()
                == target
                    .trim()
                    .to_lowercase()
        }
    }
}

/// The admin writes these patterns; `None` for one that does not compile (or
/// is absurdly large), remembered so it is not parsed again on every item.
fn regex_for(pattern: &str) -> Option<Regex> {
    if pattern
        .trim()
        .is_empty()
    {
        return None;
    }
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Regex>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let mut cache = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.len() >= 512 && !cache.contains_key(pattern) {
        cache.clear();
    }
    cache
        .entry(pattern.to_string())
        .or_insert_with(|| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .size_limit(1 << 20)
                .build()
                .ok()
        })
        .clone()
}

/// The values a condition looks at: the path, the number of tracks of a
/// type, or that property of each track of the type. `None` for a field that
/// names nothing.
fn values_of(
    field: &str,
    path: Option<&str>,
    tracks: Option<&[MediaStream]>,
) -> Option<Vec<Option<String>>> {
    if field.eq_ignore_ascii_case("Path") {
        return Some(vec![path.map(str::to_string)]);
    }
    let dot = field.find('.')?;
    if dot == 0 || dot == field.len() - 1 {
        return None;
    }
    let tracks = tracks?;
    // A misspelled type would find no track and so read as "no track has it".
    let track_type = &field[..dot];
    if !TRACK_TYPES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(track_type))
    {
        return None;
    }
    let mut property = &field[dot + 1..];
    let count = property.eq_ignore_ascii_case("Count");
    let language_count = property.eq_ignore_ascii_case("LanguageCount");
    if language_count {
        property = "Language";
    }

    let mut values = Vec::new();
    for track in tracks {
        if !track_type_name(track)
            .is_some_and(|name| name.eq_ignore_ascii_case(track_type))
        {
            continue;
        }
        if count {
            values.push(None);
        } else {
            // A property the track does not have is a typo, not an empty value.
            values.push(track_property(track, property)?);
        }
    }

    if language_count {
        let languages: HashSet<String> = values
            .iter()
            .filter_map(|language| language_key(language.as_deref()))
            .collect();
        return Some(vec![Some(
            languages
                .len()
                .to_string(),
        )]);
    }
    if count {
        return Some(vec![Some(
            values
                .len()
                .to_string(),
        )]);
    }
    Some(values)
}

/// ISO 639-2 gives some languages two codes, and files use both. The
/// bibliographic one is read as the terminology one, so "fre" and "fra" are
/// one language.
const SAME_LANGUAGE: &[(&str, &str)] = &[
    ("alb", "sqi"),
    ("arm", "hye"),
    ("baq", "eus"),
    ("bur", "mya"),
    ("chi", "zho"),
    ("cze", "ces"),
    ("dut", "nld"),
    ("fre", "fra"),
    ("geo", "kat"),
    ("ger", "deu"),
    ("gre", "ell"),
    ("ice", "isl"),
    ("mac", "mkd"),
    ("mao", "mri"),
    ("may", "msa"),
    ("per", "fas"),
    ("rum", "ron"),
    ("slo", "slk"),
    ("tib", "bod"),
    ("wel", "cym"),
];

const ISO_639_1: &[(&str, &str)] = &[
    ("aa", "aar"),
    ("ab", "abk"),
    ("ae", "ave"),
    ("af", "afr"),
    ("ak", "aka"),
    ("am", "amh"),
    ("an", "arg"),
    ("ar", "ara"),
    ("as", "asm"),
    ("av", "ava"),
    ("ay", "aym"),
    ("az", "aze"),
    ("ba", "bak"),
    ("be", "bel"),
    ("bg", "bul"),
    ("bh", "bih"),
    ("bi", "bis"),
    ("bm", "bam"),
    ("bn", "ben"),
    ("bo", "bod"),
    ("br", "bre"),
    ("bs", "bos"),
    ("ca", "cat"),
    ("ce", "che"),
    ("ch", "cha"),
    ("co", "cos"),
    ("cr", "cre"),
    ("cs", "ces"),
    ("cu", "chu"),
    ("cv", "chv"),
    ("cy", "cym"),
    ("da", "dan"),
    ("de", "deu"),
    ("dv", "div"),
    ("dz", "dzo"),
    ("ee", "ewe"),
    ("el", "ell"),
    ("en", "eng"),
    ("eo", "epo"),
    ("es", "spa"),
    ("et", "est"),
    ("eu", "eus"),
    ("fa", "fas"),
    ("ff", "ful"),
    ("fi", "fin"),
    ("fj", "fij"),
    ("fo", "fao"),
    ("fr", "fra"),
    ("fy", "fry"),
    ("ga", "gle"),
    ("gd", "gla"),
    ("gl", "glg"),
    ("gn", "grn"),
    ("gu", "guj"),
    ("gv", "glv"),
    ("ha", "hau"),
    ("he", "heb"),
    ("hi", "hin"),
    ("ho", "hmo"),
    ("hr", "hrv"),
    ("ht", "hat"),
    ("hu", "hun"),
    ("hy", "hye"),
    ("hz", "her"),
    ("ia", "ina"),
    ("id", "ind"),
    ("ie", "ile"),
    ("ig", "ibo"),
    ("ii", "iii"),
    ("ik", "ipk"),
    ("io", "ido"),
    ("is", "isl"),
    ("it", "ita"),
    ("iu", "iku"),
    ("ja", "jpn"),
    ("jv", "jav"),
    ("ka", "kat"),
    ("kg", "kon"),
    ("ki", "kik"),
    ("kj", "kua"),
    ("kk", "kaz"),
    ("kl", "kal"),
    ("km", "khm"),
    ("kn", "kan"),
    ("ko", "kor"),
    ("kr", "kau"),
    ("ks", "kas"),
    ("ku", "kur"),
    ("kv", "kom"),
    ("kw", "cor"),
    ("ky", "kir"),
    ("la", "lat"),
    ("lb", "ltz"),
    ("lg", "lug"),
    ("li", "lim"),
    ("ln", "lin"),
    ("lo", "lao"),
    ("lt", "lit"),
    ("lu", "lub"),
    ("lv", "lav"),
    ("mg", "mlg"),
    ("mh", "mah"),
    ("mi", "mri"),
    ("mk", "mkd"),
    ("ml", "mal"),
    ("mn", "mon"),
    ("mr", "mar"),
    ("ms", "msa"),
    ("mt", "mlt"),
    ("my", "mya"),
    ("na", "nau"),
    ("nb", "nob"),
    ("nd", "nde"),
    ("ne", "nep"),
    ("ng", "ndo"),
    ("nl", "nld"),
    ("nn", "nno"),
    ("no", "nor"),
    ("nr", "nbl"),
    ("nv", "nav"),
    ("ny", "nya"),
    ("oc", "oci"),
    ("oj", "oji"),
    ("om", "orm"),
    ("or", "ori"),
    ("os", "oss"),
    ("pa", "pan"),
    ("pi", "pli"),
    ("pl", "pol"),
    ("ps", "pus"),
    ("pt", "por"),
    ("qu", "que"),
    ("rm", "roh"),
    ("rn", "run"),
    ("ro", "ron"),
    ("ru", "rus"),
    ("rw", "kin"),
    ("sa", "san"),
    ("sc", "srd"),
    ("sd", "snd"),
    ("se", "sme"),
    ("sg", "sag"),
    ("si", "sin"),
    ("sk", "slk"),
    ("sl", "slv"),
    ("sm", "smo"),
    ("sn", "sna"),
    ("so", "som"),
    ("sq", "sqi"),
    ("sr", "srp"),
    ("ss", "ssw"),
    ("st", "sot"),
    ("su", "sun"),
    ("sv", "swe"),
    ("sw", "swa"),
    ("ta", "tam"),
    ("te", "tel"),
    ("tg", "tgk"),
    ("th", "tha"),
    ("ti", "tir"),
    ("tk", "tuk"),
    ("tl", "tgl"),
    ("tn", "tsn"),
    ("to", "ton"),
    ("tr", "tur"),
    ("ts", "tso"),
    ("tt", "tat"),
    ("tw", "twi"),
    ("ty", "tah"),
    ("ug", "uig"),
    ("uk", "ukr"),
    ("ur", "urd"),
    ("uz", "uzb"),
    ("ve", "ven"),
    ("vi", "vie"),
    ("vo", "vol"),
    ("wa", "wln"),
    ("wo", "wol"),
    ("xh", "xho"),
    ("yi", "yid"),
    ("yo", "yor"),
    ("za", "zha"),
    ("zh", "zho"),
    ("zu", "zul"),
];

/// One key per language, so a French dub and a French audio description
/// count once, and so do a dub from France and one from Quebec. Untagged
/// tracks do not count.
fn language_key(language: Option<&str>) -> Option<String> {
    let code = language?
        .trim()
        .to_lowercase();
    if code.is_empty() {
        return None;
    }
    // A regional tag such as "fr-CA" is still French.
    let code = match code.find(['-', '_']) {
        Some(dash) if dash > 0 => code[..dash].to_string(),
        _ => code,
    };
    if matches!(code.as_str(), "und" | "mis" | "zxx" | "mul") {
        return None;
    }
    if let Some((_, terminology)) = SAME_LANGUAGE
        .iter()
        .find(|(biblio, _)| *biblio == code)
    {
        return Some((*terminology).to_string());
    }
    // Two-letter codes are matched to the three-letter ones, so "fr" is "fra".
    if code.len() == 2
        && let Some((_, three)) = ISO_639_1
            .iter()
            .find(|(two, _)| *two == code)
    {
        return Some((*three).to_string());
    }
    Some(code)
}

// ---------------------------------------------------------------------------
// Built-in presets
// ---------------------------------------------------------------------------

/// A built-in label the admin can switch on without writing conditions.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    /// Within a group at most one preset holds, except for release tags.
    pub group: &'static str,
    pub color: &'static str,
    pub description: &'static str,
}

const fn preset(
    id: &'static str,
    label: &'static str,
    group: &'static str,
    color: &'static str,
    description: &'static str,
) -> Preset {
    Preset {
        id,
        label,
        group,
        color,
        description,
    }
}

pub(crate) const PRESETS: &[Preset] = &[
    preset(
        "8k",
        "8K",
        "resolution",
        "#DC2626",
        "Width from 7600 or height from 4300.",
    ),
    preset(
        "4k",
        "4K",
        "resolution",
        "#7C3AED",
        "Width from 3800 or height from 2000, so a 3840x1600 film counts.",
    ),
    preset(
        "1440p",
        "1440p",
        "resolution",
        "#C026D3",
        "Width from 2500 or height from 1400.",
    ),
    preset(
        "1080p",
        "1080p",
        "resolution",
        "#0284C7",
        "Width from 1800 or height from 1000.",
    ),
    preset(
        "720p",
        "720p",
        "resolution",
        "#0D9488",
        "Width from 1200 or height from 700.",
    ),
    preset(
        "480p",
        "480p",
        "resolution",
        "#A16207",
        "Width from 600 or height from 400.",
    ),
    preset("sd", "SD", "resolution", "#6B7280", "Anything smaller."),
    preset(
        "dolbyVision",
        "DV",
        "hdr",
        "#1F2937",
        "Dolby Vision, with or without an HDR10 fallback.",
    ),
    preset(
        "hdr10plus",
        "HDR10+",
        "hdr",
        "#D97706",
        "HDR10+ without Dolby Vision.",
    ),
    preset("hdr10", "HDR10", "hdr", "#CA8A04", "Plain HDR10."),
    preset("hlg", "HLG", "hdr", "#65A30D", "HLG, the broadcast HDR."),
    preset(
        "atmos",
        "Atmos",
        "audio",
        "#2563EB",
        "Dolby Atmos on any audio track.",
    ),
    preset(
        "dtsx",
        "DTS:X",
        "audio",
        "#EA580C",
        "DTS:X on any audio track.",
    ),
    preset(
        "truehd",
        "TrueHD",
        "audio",
        "#16A34A",
        "Dolby TrueHD without Atmos.",
    ),
    preset(
        "dtshdma",
        "DTS-HD MA",
        "audio",
        "#C2410C",
        "DTS-HD Master Audio without DTS:X.",
    ),
    preset("dts", "DTS", "audio", "#F97316", "Other DTS."),
    preset(
        "ddplus",
        "DD+",
        "audio",
        "#0891B2",
        "Dolby Digital Plus (E-AC-3) without Atmos.",
    ),
    preset("dd", "DD", "audio", "#64748B", "Dolby Digital (AC-3)."),
    preset(
        "7.1",
        "7.1",
        "channels",
        "#9333EA",
        "An audio track with 8 channels or more.",
    ),
    preset(
        "5.1",
        "5.1",
        "channels",
        "#6D28D9",
        "An audio track with 6 or 7 channels.",
    ),
    preset("av1", "AV1", "codec", "#DB2777", "AV1 video."),
    preset("hevc", "HEVC", "codec", "#4F46E5", "HEVC (H.265) video."),
    preset("h264", "H.264", "codec", "#475569", "H.264 (AVC) video."),
    preset("vp9", "VP9", "codec", "#A21CAF", "VP9 video."),
    preset(
        "remux",
        "REMUX",
        "release",
        "#BE123C",
        "\"REMUX\" in the file path.",
    ),
    preset(
        "imax",
        "IMAX",
        "release",
        "#0369A1",
        "\"IMAX\" in the file path, but not \"NON-IMAX\".",
    ),
];

/// Best first. A file with several tracks gets the best one's label.
const AUDIO_ORDER: [&str; 7] =
    ["atmos", "dtsx", "truehd", "dtshdma", "dts", "ddplus", "dd"];

fn dts_x() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)DTS[:\- ]?X\b").expect("static pattern"))
}

fn master_audio() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bMA\b|Master Audio").expect("static pattern"))
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// Whether `word` appears in `path` as its own token (not touching a letter
/// or digit, so "Movie_REMUX_2160p" counts and "REMUXED" does not).
/// `skip_after` rejects an occurrence by the text before it.
fn has_token(path: &str, word: &str, skip_before: impl Fn(&[char]) -> bool) -> bool {
    let chars: Vec<char> = path
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    let word: Vec<char> = word
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    if word.is_empty() || chars.len() < word.len() {
        return false;
    }
    (0..=chars.len() - word.len()).any(|start| {
        let end = start + word.len();
        chars[start..end] == word[..]
            && (start == 0 || !is_word_char(chars[start - 1]))
            && (end == chars.len() || !is_word_char(chars[end]))
            && !skip_before(&chars[..start])
    })
}

fn has_remux(path: &str) -> bool {
    has_token(path, "remux", |_| false)
}

/// IMAX, but not NON-IMAX (with any one of space, dot, underscore or dash
/// between).
fn has_imax(path: &str) -> bool {
    has_token(path, "imax", |before| {
        let ends_with_non = |s: &[char]| s.ends_with(&['n', 'o', 'n']);
        ends_with_non(before)
            || before
                .split_last()
                .is_some_and(|(sep, rest)| {
                    matches!(sep, ' ' | '.' | '_' | '-') && ends_with_non(rest)
                })
    })
}

/// The ids of every preset the item meets.
pub(crate) fn detect_presets(
    path: Option<&str>,
    tracks: &[MediaStream],
) -> HashSet<&'static str> {
    let mut found: HashSet<&'static str> = HashSet::new();

    // The widest video track, since some files carry a small second one.
    let mut video: Option<&MediaStream> = None;
    let mut video_width = -1_i64;
    let mut best_audio = usize::MAX;
    let mut channels = 0_i64;

    for track in tracks {
        match track.type_ {
            Some(MediaStreamType::Video) => {
                let width = track
                    .width
                    .unwrap_or(0);
                if width > video_width {
                    video = Some(track);
                    video_width = width;
                }
            }
            Some(MediaStreamType::Audio) => {
                best_audio = best_audio.min(audio_rank(track));
                channels = channels.max(
                    track
                        .channels
                        .unwrap_or(0),
                );
            }
            _ => {}
        }
    }

    if let Some(video) = video {
        found.extend(resolution(
            video
                .width
                .unwrap_or(0),
            video
                .height
                .unwrap_or(0),
        ));
        found.extend(dynamic_range(video));
        found.extend(video_codec(
            video
                .codec
                .as_deref(),
        ));
    }
    if let Some(audio) = AUDIO_ORDER.get(best_audio) {
        found.insert(audio);
    }
    if channels >= 8 {
        found.insert("7.1");
    } else if channels >= 6 {
        found.insert("5.1");
    }
    if let Some(path) = path.filter(|p| !p.is_empty()) {
        if has_remux(path) {
            found.insert("remux");
        }
        if has_imax(path) {
            found.insert("imax");
        }
    }
    found
}

fn resolution(width: i64, height: i64) -> Option<&'static str> {
    if width <= 0 && height <= 0 {
        return None;
    }
    // The same lines as the details page in the Moonfin apps, so a file never
    // reads 4K on its poster and 1440p once opened. Width counts, since scope
    // films are wide but short: 3840x1600 is still 4K.
    Some(if width >= 7600 || height >= 4300 {
        "8k"
    } else if width >= 3800 || height >= 2000 {
        "4k"
    } else if width >= 2500 || height >= 1400 {
        "1440p"
    } else if width >= 1800 || height >= 1000 {
        "1080p"
    } else if width >= 1200 || height >= 700 {
        "720p"
    } else if width >= 600 || height >= 400 {
        "480p"
    } else {
        "sd"
    })
}

fn dynamic_range(video: &MediaStream) -> Option<&'static str> {
    let range = video
        .video_range_type
        .map_or("", |t| t.as_str());
    let lower = range.to_ascii_lowercase();
    if lower.starts_with("dovi") && lower != "doviinvalid" {
        Some("dolbyVision")
    } else if lower == "hdr10plus" {
        Some("hdr10plus")
    } else if lower == "hdr10" {
        Some("hdr10")
    } else if lower == "hlg" {
        Some("hlg")
    } else {
        None
    }
}

fn video_codec(codec: Option<&str>) -> Option<&'static str> {
    match codec?
        .to_lowercase()
        .as_str()
    {
        "av1" => Some("av1"),
        "hevc" | "h265" => Some("hevc"),
        "h264" | "avc" => Some("h264"),
        "vp9" => Some("vp9"),
        _ => None,
    }
}

/// The index into [`AUDIO_ORDER`] of the track's label, `usize::MAX` for none.
fn audio_rank(track: &MediaStream) -> usize {
    let codec = track
        .codec
        .as_deref()
        .unwrap_or("")
        .to_lowercase();
    let spatial = track
        .audio_spatial_format
        .as_deref()
        .unwrap_or("");
    // Ffprobe puts Atmos and DTS:X in the profile, and releases often in the title.
    let text = format!(
        "{} {}",
        track
            .profile
            .as_deref()
            .unwrap_or(""),
        track
            .title
            .as_deref()
            .unwrap_or("")
    );
    if spatial.eq_ignore_ascii_case("DolbyAtmos")
        || text
            .to_lowercase()
            .contains("atmos")
    {
        return 0;
    }
    let is_dts = codec == "dts" || codec == "dca";
    if spatial.eq_ignore_ascii_case("DTSX") || (is_dts && dts_x().is_match(&text)) {
        return 1;
    }
    match codec.as_str() {
        "truehd" => 2,
        _ if is_dts && master_audio().is_match(&text) => 3,
        _ if is_dts => 4,
        "eac3" => 5,
        "ac3" => 6,
        _ => usize::MAX,
    }
}

// ---------------------------------------------------------------------------
// Which file's tracks an item is judged by
// ---------------------------------------------------------------------------

/// One stored copy of an item: its path and the tracks read from it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SourceFile {
    pub path: Option<String>,
    pub tracks: Vec<MediaStream>,
}

/// The copy with the largest picture when an item is stored several times;
/// a tie keeps the first, which is the main version. Copies whose tracks were
/// never read are not candidates.
pub(crate) fn pick_source(sources: Vec<SourceFile>) -> Option<SourceFile> {
    let pixels = |file: &SourceFile| {
        file.tracks
            .iter()
            .filter(|t| t.type_ == Some(MediaStreamType::Video))
            .map(|t| {
                t.width
                    .unwrap_or(0)
                    * t.height
                        .unwrap_or(0)
            })
            .max()
            .unwrap_or(0)
    };
    let mut best: Option<(i64, SourceFile)> = None;
    for file in sources
        .into_iter()
        .filter(|f| {
            !f.tracks
                .is_empty()
        })
    {
        let size = pixels(&file);
        if best
            .as_ref()
            .is_none_or(|(best_size, _)| size > *best_size)
        {
            best = Some((size, file));
        }
    }
    best.map(|(_, file)| file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::VideoRangeType;

    // ----- fixtures ------------------------------------------------------

    fn video(
        width: i64,
        height: i64,
        codec: &str,
        range: Option<VideoRangeType>,
    ) -> MediaStream {
        MediaStream {
            type_: Some(MediaStreamType::Video),
            width: Some(width),
            height: Some(height),
            codec: Some(codec.into()),
            video_range_type: range,
            ..Default::default()
        }
    }

    fn audio(codec: &str, channels: i64, language: &str) -> MediaStream {
        MediaStream {
            type_: Some(MediaStreamType::Audio),
            codec: Some(codec.into()),
            channels: Some(channels),
            language: Some(language.into()),
            ..Default::default()
        }
    }

    fn audio_with(
        codec: &str,
        channels: i64,
        profile: Option<&str>,
        title: Option<&str>,
    ) -> MediaStream {
        MediaStream {
            profile: profile.map(Into::into),
            title: title.map(Into::into),
            ..audio(codec, channels, "eng")
        }
    }

    /// 2160p HEVC HDR10 with a TrueHD Atmos 7.1 track and a plain AC-3 one.
    fn uhd_hdr10_atmos() -> Vec<MediaStream> {
        vec![
            video(3840, 2160, "hevc", Some(VideoRangeType::Hdr10)),
            audio_with("truehd", 8, Some("Dolby TrueHD + Dolby Atmos"), None),
            audio("ac3", 6, "fre"),
        ]
    }

    /// 1080p H.264 SDR with one stereo AAC track.
    fn hd_sdr_stereo() -> Vec<MediaStream> {
        vec![
            video(1920, 1080, "h264", Some(VideoRangeType::Sdr)),
            audio("aac", 2, "eng"),
        ]
    }

    fn found(path: &str, tracks: &[MediaStream]) -> Vec<&'static str> {
        let mut ids: Vec<_> = detect_presets(Some(path), tracks)
            .into_iter()
            .collect();
        ids.sort_unstable();
        ids
    }

    fn preset_rule(label: &str, preset: &str) -> Rule {
        Rule {
            label: label.into(),
            preset: Some(preset.into()),
            ..Default::default()
        }
    }

    fn cond(field: &str, mode: &str, op: &str, value: &str) -> Condition {
        Condition {
            field: field.into(),
            match_mode: mode.into(),
            operator: op.into(),
            value: value.into(),
        }
    }

    fn rule(label: &str, conditions: Vec<Condition>) -> Rule {
        Rule {
            label: label.into(),
            conditions,
            ..Default::default()
        }
    }

    fn labels(
        rules: &[Rule],
        path: &str,
        tracks: Option<&[MediaStream]>,
    ) -> Vec<String> {
        let refs: Vec<&Rule> = rules
            .iter()
            .collect();
        matching_badges(&refs, Some(path), tracks, &Defaults::default())
            .into_iter()
            .map(|b| b.label)
            .collect()
    }

    // ----- presets -------------------------------------------------------

    #[test]
    fn four_k_hdr10_atmos_fixture() {
        assert_eq!(
            found("/films/Dune.mkv", &uhd_hdr10_atmos()),
            vec!["4k", "7.1", "atmos", "hdr10", "hevc"]
        );
    }

    #[test]
    fn hd_sdr_stereo_fixture() {
        assert_eq!(
            found("/films/Heat.mkv", &hd_sdr_stereo()),
            vec!["1080p", "h264"]
        );
    }

    #[test]
    fn dolby_vision_profile_5_is_dv_and_never_hdr10() {
        let tracks = vec![
            MediaStream {
                dv_profile: Some(5),
                ..video(3840, 2160, "hevc", Some(VideoRangeType::Dovi))
            },
            audio("eac3", 6, "eng"),
        ];
        assert_eq!(
            found("/tv/Show.S01E01.mkv", &tracks),
            vec!["4k", "5.1", "ddplus", "dolbyVision", "hevc"]
        );
        let with_fallback = vec![video(
            3840,
            2160,
            "hevc",
            Some(VideoRangeType::DoviWithHdr10),
        )];
        let ids = found("/a.mkv", &with_fallback);
        assert!(ids.contains(&"dolbyVision") && !ids.contains(&"hdr10"));
    }

    #[test]
    fn other_hdr_flavours() {
        let range = |r| found("/a.mkv", &[video(3840, 2160, "hevc", Some(r))]);
        assert!(range(VideoRangeType::Hdr10Plus).contains(&"hdr10plus"));
        assert!(range(VideoRangeType::Hlg).contains(&"hlg"));
        let sdr = range(VideoRangeType::Sdr);
        assert!(!sdr.contains(&"hdr10") && !sdr.contains(&"dolbyVision"));
    }

    #[test]
    fn resolutions_follow_the_details_page() {
        let res = |w, h| found("/a.mkv", &[video(w, h, "x", None)]);
        assert!(res(3840, 1600).contains(&"4k"));
        assert!(!res(3840, 1600).contains(&"1080p"));
        assert!(res(3600, 1500).contains(&"1440p"));
        assert!(res(2560, 1440).contains(&"1440p"));
        assert!(res(1440, 1080).contains(&"1080p"));
        assert!(res(720, 480).contains(&"480p"));
        assert!(res(480, 360).contains(&"sd"));
        assert!(res(7680, 4320).contains(&"8k"));
        // No picture size means no resolution label.
        assert!(found("/a.mkv", &[video(0, 0, "x", None)]).is_empty());
    }

    #[test]
    fn the_widest_video_track_is_the_one_judged() {
        let tracks = vec![
            video(640, 360, "h264", None),
            video(1920, 1080, "hevc", None),
        ];
        assert_eq!(found("/a.mkv", &tracks), vec!["1080p", "hevc"]);
    }

    #[test]
    fn best_audio_wins_and_atmos_hides_truehd() {
        let ids = found("/a.mkv", &uhd_hdr10_atmos());
        assert!(
            ids.contains(&"atmos") && !ids.contains(&"truehd") && !ids.contains(&"dd")
        );
        assert!(ids.contains(&"7.1") && !ids.contains(&"5.1"));
    }

    #[test]
    fn dts_family_is_ranked() {
        let one =
            |p: &str, ch| found("/a.mkv", &[audio_with("dts", ch, Some(p), None)]);
        assert_eq!(one("DTS-HD MA + DTS:X", 8), vec!["7.1", "dtsx"]);
        assert_eq!(one("DTS-HD MA", 6), vec!["5.1", "dtshdma"]);
        assert_eq!(one("DTS", 6), vec!["5.1", "dts"]);
        // Atmos in the title is enough.
        let titled = audio_with("eac3", 6, None, Some("English Atmos"));
        assert!(found("/a.mkv", &[titled]).contains(&"atmos"));
        // The spatial-format field wins over everything.
        let spatial = MediaStream {
            audio_spatial_format: Some("DolbyAtmos".into()),
            ..audio("eac3", 6, "eng")
        };
        assert!(found("/a.mkv", &[spatial]).contains(&"atmos"));
    }

    #[test]
    fn release_tags_are_found_between_underscores_and_nowhere_else() {
        let none: &[MediaStream] = &[];
        let ids = found("/films/Movie_2025_IMAX_REMUX_2160p.mkv", none);
        assert_eq!(ids, vec!["imax", "remux"]);
        assert!(found("/films/Movie_REMUXED_2160p.mkv", none).is_empty());
        assert!(found("/films/Movie_NON_IMAX.mkv", none).is_empty());
        assert!(found("/films/Dune.2021.NON-IMAX.2160p.mkv", none).is_empty());
        assert!(found("/films/Dune.2021.NON IMAX.mkv", none).is_empty());
        assert_eq!(
            found("/films/Dune.2021.IMAX.2160p.REMUX.mkv", none),
            vec!["imax", "remux"]
        );
    }

    // ----- rules ---------------------------------------------------------

    #[test]
    fn a_preset_rule_ignores_conditions_and_uses_its_detection() {
        let rules = [Rule {
            conditions: vec![cond("Path", "any", "contains", "never-there")],
            ..preset_rule("UHD", "4k")
        }];
        let tracks = uhd_hdr10_atmos();
        assert_eq!(labels(&rules, "/a.mkv", Some(&tracks)), vec!["UHD"]);
        assert!(labels(&rules, "/a.mkv", Some(&hd_sdr_stereo())).is_empty());
    }

    #[test]
    fn a_rule_with_no_conditions_never_badges_anything() {
        assert!(
            labels(&[rule("All", vec![])], "/a.mkv", Some(&hd_sdr_stereo())).is_empty()
        );
    }

    #[test]
    fn audio_conditions_any_none_every() {
        let tracks = uhd_hdr10_atmos(); // eng truehd, fre ac3
        let r = |mode, op, value| {
            labels(
                &[rule("X", vec![cond("Audio.Language", mode, op, value)])],
                "/a.mkv",
                Some(&tracks),
            )
            .len()
                == 1
        };
        assert!(r("any", "is", "fre"));
        // Bibliographic and terminology codes are written as typed here, "is" is text.
        assert!(!r("any", "is", "fra"));
        assert!(r("none", "is", "ger"));
        assert!(!r("none", "is", "fre"));
        assert!(!r("every", "is", "eng"));
        assert!(r("every", "oneOf", "eng, fre"));
        // "every" needs at least one track of that type.
        let video_only = [video(1920, 1080, "h264", None)];
        let every_french = [rule(
            "X",
            vec![cond("Audio.Language", "every", "is", "fre")],
        )];
        assert!(labels(&every_french, "/a.mkv", Some(&video_only)).is_empty());
    }

    #[test]
    fn numeric_and_count_conditions() {
        let tracks = uhd_hdr10_atmos();
        let holds = |field: &str, op: &str, value: &str| {
            condition_holds(
                &cond(field, "any", op, value),
                Some("/a.mkv"),
                Some(&tracks),
            )
        };
        assert!(holds("Video.Height", "atLeast", "2160"));
        assert!(!holds("Video.Height", "moreThan", "2160"));
        assert!(holds("Audio.Channels", "is", "8.0"));
        assert!(holds("Audio.Channels", "lessThan", "7"));
        assert!(holds("Audio.Count", "is", "2"));
        assert!(holds("Audio.Count", "atMost", "2"));
        assert!(holds("Video.Count", "is", "1"));
        assert!(holds("Subtitle.Count", "is", "0"));
        assert!(holds("Audio.LanguageCount", "atLeast", "2"));
    }

    #[test]
    fn language_count_treats_alias_codes_and_regions_as_one_language() {
        let tracks = vec![
            audio("ac3", 6, "fre"),
            audio("ac3", 6, "fra"),
            audio("ac3", 6, "fr-CA"),
            audio("ac3", 6, "fr"),
            audio("ac3", 2, "und"),
            audio("ac3", 2, "eng"),
        ];
        let c = cond("Audio.LanguageCount", "any", "is", "2");
        assert!(condition_holds(&c, None, Some(&tracks)));
    }

    #[test]
    fn unreadable_tracks_fail_every_track_condition_even_none() {
        let c = cond("Audio.Language", "none", "is", "fre");
        assert!(!condition_holds(&c, Some("/a.mkv"), None));
        assert!(condition_holds(&c, Some("/a.mkv"), Some(&hd_sdr_stereo())));
        // The path never needs tracks.
        assert!(condition_holds(
            &cond("Path", "any", "contains", "A.MKV"),
            Some("/a.mkv"),
            None
        ));
    }

    #[test]
    fn typos_and_unusable_values_fail_the_whole_condition() {
        let tracks = hd_sdr_stereo();
        let fails = |c: Condition| !condition_holds(&c, Some("/a.mkv"), Some(&tracks));
        assert!(fails(cond("Audio.Lnaguage", "none", "is", "fre")));
        assert!(fails(cond("Audoi.Language", "none", "is", "fre")));
        assert!(fails(cond("Audio.", "any", "is", "x")));
        assert!(fails(cond("Audio.Language", "none", "is", "  ")));
        assert!(fails(cond("Audio.Channels", "any", "atLeast", "six")));
        assert!(fails(cond("Audio.Title", "none", "matches", "(")));
        assert!(fails(cond("Audio.Title", "any", "sortof", "x")));
        assert!(fails(cond("", "any", "is", "x")));
    }

    #[test]
    fn regex_and_legacy_not_matches() {
        let tracks = vec![audio_with("ac3", 6, None, Some("VFQ 5.1"))];
        let holds = |mode, op, value| {
            condition_holds(&cond("Audio.Title", mode, op, value), None, Some(&tracks))
        };
        assert!(holds("any", "matches", r"^vfq\b"));
        assert!(!holds("any", "matches", r"^vff"));
        assert!(holds("any", "notMatches", r"^vff"));
        assert!(!holds("any", "notMatches", r"^vfq"));
    }

    #[test]
    fn boolean_and_enum_properties_read_like_jellyfin() {
        let tracks = vec![
            MediaStream {
                is_default: Some(true),
                ..audio("ac3", 6, "eng")
            },
            video(3840, 2160, "hevc", Some(VideoRangeType::Hdr10)),
        ];
        let holds = |field, value| {
            condition_holds(&cond(field, "any", "is", value), None, Some(&tracks))
        };
        assert!(holds("Audio.IsDefault", "true"));
        assert!(holds("Audio.IsForced", "false"));
        assert!(holds("Video.VideoRangeType", "HDR10"));
        assert!(holds("Audio.AudioSpatialFormat", "None"));
    }

    #[test]
    fn rules_sharing_a_label_are_alternatives_and_show_once() {
        let rules = [
            rule("HD", vec![cond("Video.Height", "any", "atLeast", "2160")]),
            rule("HD", vec![cond("Video.Height", "any", "atLeast", "1080")]),
            rule("hd", vec![cond("Video.Height", "any", "atLeast", "720")]),
        ];
        assert_eq!(labels(&rules, "/a.mkv", Some(&hd_sdr_stereo())), vec!["HD"]);
    }

    #[test]
    fn an_icon_only_rule_is_keyed_by_its_icon() {
        let icon_rule = |icon: &str| Rule {
            icon: Some(icon.into()),
            ..preset_rule("", "1080p")
        };
        let rules = [
            icon_rule("STAR"),
            icon_rule("star"),
            icon_rule("flag-fr"),
            icon_rule("nope"),
        ];
        let refs: Vec<&Rule> = rules
            .iter()
            .collect();
        let badges =
            matching_badges(&refs, None, Some(&hd_sdr_stereo()), &Defaults::default());
        let icons: Vec<_> = badges
            .iter()
            .map(|b| {
                b.icon
                    .as_str()
            })
            .collect();
        assert_eq!(icons, vec!["star", "flag-fr"]);
        assert!(
            badges
                .iter()
                .all(|b| b
                    .label
                    .is_empty())
        );
        assert!(shown_key(&rules[3]).is_none());
    }

    #[test]
    fn empty_settings_come_from_the_defaults_and_bad_ones_are_dropped() {
        let rule = Rule {
            color: "nope".into(),
            corner: Some("middle".into()),
            opacity: Some(500),
            size: Some("LARGE".into()),
            ..preset_rule("4K", "4k")
        };
        let defaults = Defaults {
            style: "glass".into(),
            corner: "bottomRight".into(),
            opacity: 80,
            ..Default::default()
        };
        let badge =
            matching_badges(&[&rule], None, Some(&uhd_hdr10_atmos()), &defaults)
                .pop()
                .unwrap();
        assert_eq!(badge.color, "#2563EB");
        assert_eq!(badge.style, BadgeStyle::Glass);
        assert_eq!(badge.corner, BadgeCorner::BottomRight);
        assert_eq!(badge.opacity, 100);
        assert_eq!(badge.size, BadgeSize::Large);
        assert_eq!(badge.shape, BadgeShape::Rounded);
        assert_eq!(badge.text_color, "");
        assert_eq!(
            serde_json::to_value(&badge).unwrap(),
            json!({
                "label": "4K", "color": "#2563EB", "textColor": "", "style": "glass",
                "opacity": 100, "size": "large", "corner": "bottomRight",
                "shape": "rounded", "icon": ""
            })
        );
        // Low opacity is raised to the floor; hex colours are upper-cased.
        let low = Rule {
            opacity: Some(1),
            color: "#abcdef".into(),
            text_color: Some("#000000".into()),
            ..preset_rule("4K", "4k")
        };
        let badge = matching_badges(&[&low], None, Some(&uhd_hdr10_atmos()), &defaults)
            .pop()
            .unwrap();
        assert_eq!(
            (
                badge.opacity,
                badge
                    .color
                    .as_str(),
                badge
                    .text_color
                    .as_str()
            ),
            (10, "#ABCDEF", "#000000")
        );
    }

    #[test]
    fn xlarge_serialises_as_moonbase_spells_it() {
        assert_eq!(
            serde_json::to_value(BadgeSize::XLarge).unwrap(),
            json!("xlarge")
        );
        assert_eq!(
            "XLARGE"
                .parse::<BadgeSize>()
                .unwrap(),
            BadgeSize::XLarge
        );
    }

    #[test]
    fn a_rule_limited_to_users_or_devices_only_reaches_them() {
        let me = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        let rules = vec![
            Rule {
                user_ids: vec![
                    me.simple()
                        .to_string(),
                ],
                ..preset_rule("A", "4k")
            },
            Rule {
                user_ids: vec![other.to_string()],
                ..preset_rule("B", "4k")
            },
            Rule {
                profiles: vec![" TV ".into()],
                ..preset_rule("C", "4k")
            },
            Rule {
                enabled: false,
                ..preset_rule("D", "4k")
            },
            preset_rule("E", "4k"),
            preset_rule("  ", "4k"),
        ];
        let names = |user, profile| {
            rules_for_viewer(&rules, user, profile)
                .into_iter()
                .map(|r| {
                    r.label
                        .clone()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(names(Some(me), Some("tv")), vec!["A", "C", "E"]);
        assert_eq!(names(Some(me), Some("mobile")), vec!["A", "E"]);
        assert_eq!(names(Some(me), None), vec!["A", "E"]);
        assert_eq!(names(None, Some("TV")), vec!["C", "E"]);
    }

    #[test]
    fn explain_reports_why_each_rule_did_or_did_not_show() {
        let rules = vec![
            rule(
                "A",
                vec![
                    cond("Video.Height", "any", "atLeast", "2160"),
                    cond("Audio.Count", "any", "is", "9"),
                ],
            ),
            rule("B", vec![cond("Video.Height", "any", "atLeast", "2160")]),
            rule("B", vec![cond("Video.Height", "any", "atLeast", "1000")]),
            Rule {
                enabled: false,
                ..rule("C", vec![])
            },
            rule("", vec![]),
            preset_rule("4K", "4k"),
        ];
        let results = explain(&rules, Some("/a.mkv"), Some(&uhd_hdr10_atmos()));
        let outcomes: Vec<_> = results
            .iter()
            .map(|r| r.outcome)
            .collect();
        assert_eq!(
            outcomes,
            vec!["notMet", "shown", "sameText", "off", "noText", "shown"]
        );
        assert_eq!(results[0].conditions, vec![true, false]);
        assert!(
            results[5]
                .conditions
                .is_empty()
        );
    }

    #[test]
    fn describe_tracks_lists_type_and_non_empty_values() {
        let rows = describe_tracks(&uhd_hdr10_atmos());
        assert_eq!(rows[0]["Type"], "Video");
        assert_eq!(rows[0]["Width"], "3840");
        assert_eq!(rows[0]["VideoRangeType"], "HDR10");
        assert!(
            rows[0]
                .get("Language")
                .is_none()
        );
        assert_eq!(rows[1]["Profile"], "Dolby TrueHD + Dolby Atmos");
        assert_eq!(rows[1]["IsDefault"], "False");
    }

    // ----- which copy ------------------------------------------------------

    #[test]
    fn the_largest_picture_wins_and_a_tie_keeps_the_first() {
        let file = |path: &str, w, h| SourceFile {
            path: Some(path.into()),
            tracks: vec![video(w, h, "hevc", None), audio("ac3", 6, "eng")],
        };
        let best = pick_source(vec![
            file("a.1080p", 1920, 800),
            file("b.2160p", 3840, 1600),
        ])
        .unwrap();
        assert_eq!(
            best.path
                .as_deref(),
            Some("b.2160p")
        );
        let tie = pick_source(vec![file("main", 1920, 1080), file("alt", 1920, 1080)])
            .unwrap();
        assert_eq!(
            tie.path
                .as_deref(),
            Some("main")
        );
        // Copies nobody read are not candidates; nothing readable gives nothing.
        let unread = SourceFile {
            path: Some("unread".into()),
            tracks: vec![],
        };
        assert_eq!(
            pick_source(vec![unread.clone(), file("read", 640, 480)])
                .unwrap()
                .path
                .as_deref(),
            Some("read")
        );
        assert!(pick_source(vec![unread]).is_none());
        assert!(pick_source(vec![]).is_none());
    }

    // ----- version -----------------------------------------------------------

    #[test]
    fn the_no_rules_version_is_the_one_moonbase_reports() {
        assert_eq!(rules_version(&Config::default()), EMPTY_VERSION);
    }

    #[test]
    fn version_follows_every_setting_that_changes_what_clients_draw() {
        let base = Config {
            rules: vec![preset_rule("4K", "4k")],
            ..Default::default()
        };
        let version = rules_version(&base);
        assert_ne!(version, EMPTY_VERSION);
        assert_eq!(version, rules_version(&base.clone()));
        let changed = |f: &dyn Fn(&mut Config)| {
            let mut c = base.clone();
            f(&mut c);
            rules_version(&c)
        };
        assert_ne!(version, changed(&|c| c.rules[0].label = "UHD".into()));
        assert_ne!(version, changed(&|c| c.rules[0].color = "#000000".into()));
        assert_ne!(version, changed(&|c| c.rules[0].enabled = false));
        assert_ne!(version, changed(&|c| c.rules[0].opacity = Some(50)));
        assert_ne!(
            version,
            changed(&|c| c.rules[0]
                .conditions
                .push(cond("Path", "any", "is", "x")))
        );
        assert_ne!(
            version,
            changed(&|c| c.rules[0]
                .user_ids
                .push("x".into()))
        );
        assert_ne!(
            version,
            changed(&|c| c
                .defaults
                .corner = "topRight".into())
        );
        assert_ne!(
            version,
            changed(&|c| c
                .defaults
                .max_per_corner = 3)
        );
        // Rule order matters.
        let mut two = base.clone();
        two.rules
            .push(preset_rule("HDR", "hdr10"));
        let mut swapped = two.clone();
        swapped
            .rules
            .reverse();
        assert_ne!(rules_version(&two), rules_version(&swapped));
    }

    #[test]
    fn version_hashes_utf16_units_like_dotnet_chars() {
        // A supplementary-plane label hashes as two UTF-16 units.
        let a = Config {
            rules: vec![preset_rule("\u{1F3AC}", "4k")],
            ..Default::default()
        };
        let b = Config {
            rules: vec![preset_rule("\u{1F3AD}", "4k")],
            ..Default::default()
        };
        assert_ne!(rules_version(&a), rules_version(&b));
        assert_eq!(rules_version(&a).len(), 16);
    }

    // ----- wire shapes ---------------------------------------------------------

    #[test]
    fn pascal_and_camel_case_bodies_read_the_same_with_moonbase_defaults() {
        let pascal: Config = serde_json::from_value(camel_case_keys(json!({
            "Rules": [{
                "Label": "VFQ", "Color": null, "UserIds": null,
                "Conditions": [{ "Field": "Audio.Title", "Value": "VFQ" }],
                "Profiles": ["tv"], "Opacity": 80
            }],
            "Defaults": { "Corner": "topRight", "MaxPerCorner": 3 }
        })))
        .unwrap();
        let camel: Config = serde_json::from_value(json!({
            "rules": [{
                "label": "VFQ",
                "conditions": [{ "field": "Audio.Title", "value": "VFQ" }],
                "profiles": ["tv"], "opacity": 80
            }],
            "defaults": { "corner": "topRight", "maxPerCorner": 3 }
        }))
        .unwrap();
        assert_eq!(pascal, camel);
        let rule = &pascal.rules[0];
        assert_eq!(rule.color, "#2563EB");
        assert!(rule.enabled);
        assert_eq!(rule.conditions[0].match_mode, "any");
        assert_eq!(rule.conditions[0].operator, "contains");
        assert_eq!(
            pascal
                .defaults
                .style,
            "solid"
        );
        assert_eq!(
            pascal
                .defaults
                .max_per_corner,
            3
        );
    }

    #[test]
    fn presets_and_flags_are_complete() {
        assert_eq!(PRESETS.len(), 26);
        assert!(
            PRESETS
                .iter()
                .all(|p| p
                    .color
                    .starts_with('#')
                    && !p
                        .description
                        .is_empty())
        );
        assert!(FLAG_CODES.contains(&"fr") && FLAG_CODES.contains(&"gb-sct"));
        assert!(FLAG_CODES.len() > 250);
        assert_eq!(ISO_639_1.len(), 184);
    }
}
