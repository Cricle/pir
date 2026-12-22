use super::*;

/// Parse a strict `<major>.<minor>.<patch>[-prerelease][+build]` version into
/// its precedence-relevant parts; build metadata is validated but dropped
/// (semver precedence ignores it). The npm `semver` package accepts a wider
/// grammar — this covers the plain versions `npm view` returns.
pub(super) fn parse_npm_version(version: &str) -> Option<(u64, u64, u64, Vec<String>)> {
    let (core_and_pre, build) = match version.split_once('+') {
        Some((left, build)) => (left, Some(build)),
        None => (version, None),
    };
    if let Some(build) = build {
        if !valid_semver_identifiers(build, false) {
            return None;
        }
    }
    let (core, prerelease) = match core_and_pre.split_once('-') {
        Some((core, prerelease)) => (core, Some(prerelease)),
        None => (core_and_pre, None),
    };
    let mut parts = core.split('.');
    let major = parse_version_number(parts.next()?)?;
    let minor = parse_version_number(parts.next()?)?;
    let patch = parse_version_number(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let mut identifiers: Vec<String> = Vec::new();
    if let Some(prerelease) = prerelease {
        if !valid_semver_identifiers(prerelease, true) {
            return None;
        }
        identifiers = prerelease.split('.').map(str::to_owned).collect();
    }
    Some((major, minor, patch, identifiers))
}

/// Validate a dot-separated semver identifier list; numeric identifiers must
/// not carry leading zeros (prerelease only — build metadata is exempt).
pub(super) fn valid_semver_identifiers(text: &str, numeric_no_leading_zero: bool) -> bool {
    text.split('.').all(|identifier| {
        if identifier.is_empty()
            || !identifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return false;
        }
        if numeric_no_leading_zero
            && identifier.len() > 1
            && identifier.starts_with('0')
            && identifier.chars().all(|c| c.is_ascii_digit())
        {
            return false;
        }
        true
    })
}

/// A numeric version component (ASCII digits, no leading zero unless `0`).
pub(super) fn parse_version_number(text: &str) -> Option<u64> {
    if text.is_empty()
        || !text.chars().all(|c| c.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return None;
    }
    text.parse().ok()
}

/// Semver precedence comparison (upstream `semver.gt` in
/// `shouldUpdateNpmSource`, package-manager.ts:1190); `None` when either side
/// does not parse as a plain version.
pub(super) fn compare_npm_versions(left: &str, right: &str) -> Option<Ordering> {
    let (left_major, left_minor, left_patch, left_pre) = parse_npm_version(left.trim())?;
    let (right_major, right_minor, right_patch, right_pre) = parse_npm_version(right.trim())?;
    let core = (left_major, left_minor, left_patch).cmp(&(right_major, right_minor, right_patch));
    if core != Ordering::Equal {
        return Some(core);
    }
    Some(compare_prerelease(&left_pre, &right_pre))
}

/// Prerelease precedence: a release outranks any prerelease; numeric
/// identifiers compare numerically and rank below alphanumeric ones.
pub(super) fn compare_prerelease(left: &[String], right: &[String]) -> Ordering {
    match (left.is_empty(), right.is_empty()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            for (left_identifier, right_identifier) in left.iter().zip(right) {
                let left_numeric = left_identifier.chars().all(|c| c.is_ascii_digit());
                let right_numeric = right_identifier.chars().all(|c| c.is_ascii_digit());
                let ordering = match (left_numeric, right_numeric) {
                    (true, true) => match (
                        left_identifier.parse::<u64>(),
                        right_identifier.parse::<u64>(),
                    ) {
                        (Ok(left_number), Ok(right_number)) => left_number.cmp(&right_number),
                        _ => left_identifier.cmp(right_identifier),
                    },
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => left_identifier.cmp(right_identifier),
                };
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            left.len().cmp(&right.len())
        }
    }
}

/// One npm range component set after the partial-version grammar has been
/// applied (`1` / `1.2` / `1.2.x` / `1.2.3[-pre][+build]`).
pub(super) struct NpmPartialVersion {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
    /// The `-prerelease` / `+build` suffix carried through verbatim.
    suffix: String,
}

impl NpmPartialVersion {
    /// The concrete lower bound npm substitutes for a partial version
    /// (`1.2` → `1.2.0`, `1` → `1.0.0`).
    fn floor(&self) -> String {
        format!(
            "{}.{}.{}{}",
            self.major,
            self.minor.unwrap_or(0),
            self.patch.unwrap_or(0),
            self.suffix
        )
    }

    /// The exclusive upper bound npm uses for a partial version: bump the
    /// last specified component (`1` → `<2.0.0`, `1.2` → `<1.3.0`).
    fn exclusive_upper(&self) -> String {
        match (self.minor, self.patch) {
            (Some(minor), None) => format!("{}.{}.0", self.major, minor + 1),
            (None, _) => format!("{}.0.0", self.major + 1),
            // Fully specified versions never take this path.
            (Some(minor), Some(patch)) => format!("{}.{}.{}", self.major, minor, patch + 1),
        }
    }

    /// The caret upper bound with npm's 0.x rules (`^1.2` → `<2.0.0`,
    /// `^0.2` → `<0.3.0`, `^0.0` → `<0.1.0`, `^0` → `<1.0.0`).
    fn caret_upper(&self) -> String {
        match (self.major, self.minor) {
            (0, None) => "<1.0.0".to_owned(),
            (0, Some(minor)) if minor > 0 => format!("<0.{}.0", minor + 1),
            (0, Some(_)) => "<0.1.0".to_owned(),
            (major, _) => format!("<{}.0.0", major + 1),
        }
    }
}

pub(super) fn is_wildcard_npm_component(component: &str) -> bool {
    matches!(component, "*" | "x" | "X")
}

/// Parse one npm range component set (`^`-body), applying the partial-version
/// grammar (`1` / `1.2` / `1.2.x`). `None` when the text is not a valid range
/// component.
pub(super) fn parse_npm_partial_version(body: &str) -> Option<NpmPartialVersion> {
    let body = body.trim();
    let body = body.strip_prefix('v').unwrap_or(body);
    let (core, suffix) = match body.find(['-', '+']) {
        Some(index) => (&body[..index], &body[index..]),
        None => (body, ""),
    };
    if core.is_empty() {
        return None;
    }
    let components: Vec<&str> = core.split('.').collect();
    if components.is_empty() || components.len() > 3 {
        return None;
    }
    let mut numbers: Vec<u64> = Vec::new();
    let mut wildcard = false;
    for (index, component) in components.iter().enumerate() {
        if is_wildcard_npm_component(component) {
            // Once a component is a wildcard every remaining one must be too
            // (`1.x.2` is not a valid npm range).
            if components[index..]
                .iter()
                .any(|component| !is_wildcard_npm_component(component))
            {
                return None;
            }
            wildcard = true;
            break;
        }
        if wildcard || component.is_empty() {
            return None;
        }
        numbers.push(parse_version_number(component)?);
    }
    if numbers.is_empty() {
        return None;
    }
    // A prerelease/build suffix needs the fully specified version npm's
    // grammar expects (`^1.2-beta` is not a valid range).
    if !suffix.is_empty() && (numbers.len() < 3 || wildcard) {
        return None;
    }
    Some(NpmPartialVersion {
        major: numbers[0],
        minor: numbers.get(1).copied(),
        patch: numbers.get(2).copied(),
        suffix: suffix.to_owned(),
    })
}

/// Compile one npm comparator (`^1.2.3`, `~1.2`, `>=1.0.0`, `1.2.x`, …).
/// `Ok(None)` is a comparator that matches every version (`*`); `Err(())`
/// marks the whole configured version as not-a-range.
pub(super) fn normalize_npm_comparator(token: &str) -> Result<Option<String>, ()> {
    let (operator, body) = ["~>", ">=", "<=", ">", "<", "=", "^", "~"]
        .iter()
        .find_map(|operator| token.strip_prefix(operator).map(|rest| (*operator, rest)))
        .unwrap_or(("", token));
    let body = body.trim();
    if body.is_empty() || body == "*" || is_wildcard_npm_component(body) {
        return match operator {
            "" | "=" | "^" | "~" | "~>" | ">=" => Ok(None),
            _ => Err(()),
        };
    }
    if body.split('.').all(is_wildcard_npm_component) {
        // `x.x` / `*.*` are wildcard ranges too.
        return match operator {
            "" | "=" | "^" | "~" | "~>" | ">=" => Ok(None),
            _ => Err(()),
        };
    }
    let partial = parse_npm_partial_version(body).ok_or(())?;
    let fully_specified = partial.minor.is_some() && partial.patch.is_some();
    if fully_specified {
        let version = partial.floor();
        let operator = match operator {
            "" | "=" => "=",
            "~>" => "~",
            other => other,
        };
        return Ok(Some(format!("{operator}{version}")));
    }
    // `^1.2` keeps the caret grammar (the 0.x bumps depend on the major).
    if operator == "^" {
        return Ok(Some(format!(
            ">={}, <{}",
            partial.floor(),
            partial.caret_upper()
        )));
    }
    let floor = partial.floor();
    let comparator = match operator {
        // Bare `1` / `1.2` and `=` are wildcard ranges: `>=1.2.0 <1.3.0`.
        "" | "=" => format!(">={floor}, <{}", partial.exclusive_upper()),
        "~" | "~>" => format!(">={floor}, <{}", partial.exclusive_upper()),
        ">=" => format!(">={floor}"),
        "<" => format!("<{floor}"),
        // `>1.2` is `>=1.3.0`; `<=1.2` is `<1.3.0` (npm's partial semantics).
        ">" => format!(">={}", partial.exclusive_upper()),
        "<=" => format!("<{}", partial.exclusive_upper()),
        _ => return Err(()),
    };
    Ok(Some(comparator))
}

/// Normalize one `||` alternative into the `semver` crate's comparator
/// grammar (comma-separated). npm's hyphen ranges (`1.2.3 - 2.3.4`) and
/// whitespace-separated conjunctions (`>=1.0.0 <2.0.0`) are translated;
/// anything the npm range grammar rejects yields `None`.
pub(super) fn normalize_npm_range_alternative(alternative: &str) -> Option<String> {
    let alternative = alternative.trim();
    if alternative.is_empty() {
        return Some("*".to_owned());
    }
    let tokens: Vec<&str> = alternative.split_whitespace().collect();
    if let Some(index) = tokens.iter().position(|token| *token == "-") {
        if index != 1 || tokens.len() != 3 {
            return None;
        }
        let lower = parse_npm_partial_version(tokens[0])?;
        let upper = parse_npm_partial_version(tokens[2])?;
        let upper = match (upper.minor, upper.patch) {
            (Some(_), Some(_)) => format!("<={}", upper.floor()),
            (Some(_), None) => format!("<{}", upper.exclusive_upper()),
            (None, _) => format!("<{}", upper.exclusive_upper()),
        };
        return Some(format!(">={}, {upper}", lower.floor()));
    }
    let mut comparators: Vec<String> = Vec::new();
    for token in alternative.split(|character: char| character.is_whitespace() || character == ',')
    {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if let Some(comparator) = normalize_npm_comparator(token).ok()? {
            comparators.push(comparator);
        }
    }
    if comparators.is_empty() {
        return Some("*".to_owned());
    }
    Some(comparators.join(", "))
}

/// The npm version ranges a configured `@version` denotes (upstream
/// `getNpmVersionRange`: `semver.validRange(version)`). `None` means "not a
/// range" — a dist-tag such as `latest`, or a form outside the supported
/// grammar — and any installed version counts as matching, exactly like
/// upstream's `source.range ? satisfies(...) : true`.
pub(super) fn npm_version_ranges(version: &str) -> Option<Vec<VersionReq>> {
    let version = version.trim();
    if version.is_empty() {
        return None;
    }
    let mut ranges = Vec::new();
    for alternative in version.split("||") {
        let normalized = normalize_npm_range_alternative(alternative)?;
        let range = VersionReq::parse(&normalized).ok()?;
        ranges.push(range);
    }
    (!ranges.is_empty()).then_some(ranges)
}
