use super::{
    definition::SkillInfo,
    substitution::{SubstitutionError, SubstitutionLimits},
};

impl Default for SubstitutionLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 1024 * 1024,
            max_output_bytes: 1024 * 1024,
            max_work_bytes: 64 * 1024 * 1024,
        }
    }
}
pub(super) struct SubstitutionContext<'a> {
    pub skill_dir: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub package_root: Option<&'a str>,
    pub package_data: Option<&'a str>,
}

fn push_checked(
    out: &mut String,
    work: &mut usize,
    chunk: &str,
    limits: SubstitutionLimits,
) -> Result<(), SubstitutionError> {
    let next_len = out
        .len()
        .checked_add(chunk.len())
        .ok_or(SubstitutionError::OutputLimit)?;
    if next_len > limits.max_output_bytes {
        return Err(SubstitutionError::OutputLimit);
    }
    *work = work
        .checked_add(chunk.len())
        .filter(|w| *w <= limits.max_work_bytes)
        .ok_or(SubstitutionError::WorkLimit)?;
    out.try_reserve(chunk.len())
        .map_err(|_| SubstitutionError::Allocation)?;
    out.push_str(chunk);
    Ok(())
}

fn parse_index(bytes: &[u8]) -> Option<(usize, usize)> {
    let digits = bytes.iter().take_while(|c| c.is_ascii_digit()).count();
    let digit_bytes = bytes.get(..digits)?;
    if digits == 0 || (digits > 1 && digit_bytes.first() == Some(&b'0')) {
        return None;
    }
    let index = digit_bytes.iter().try_fold(0usize, |n, byte| {
        n.checked_mul(10)?.checked_add(usize::from(byte - b'0'))
    })?;
    Some((index, digits))
}

/// Single-pass template substitution over the original skill body.
///
/// Substituted values (`$ARGUMENTS`, `$0`, `${SKILL_DIR}`, etc.) are emitted
/// directly to the output buffer and are never re-scanned, preventing
/// attacker-controlled arguments from triggering secondary expansion of
/// `${SKILL_DIR}`, `${SESSION_ID}`, `${PACKAGE_ROOT}`, or `${PACKAGE_DATA}`.
pub(super) fn apply_substitutions_bounded(
    body: &mut String,
    args: Option<&str>,
    context: &SubstitutionContext<'_>,
    limits: SubstitutionLimits,
) -> Result<(), SubstitutionError> {
    let extra = [
        args,
        context.skill_dir,
        context.session_id,
        context.package_root,
        context.package_data,
    ]
    .into_iter()
    .flatten()
    .try_fold(0usize, |n, v| n.checked_add(v.len()))
    .ok_or(SubstitutionError::InputLimit)?;
    let input = body
        .len()
        .checked_add(extra)
        .ok_or(SubstitutionError::InputLimit)?;
    if input > limits.max_input_bytes {
        return Err(SubstitutionError::InputLimit);
    }
    let mut work = input;
    if work > limits.max_work_bytes {
        return Err(SubstitutionError::WorkLimit);
    }
    let arguments = args.unwrap_or("");
    let values = arguments.split_whitespace().collect::<Vec<_>>();
    let ceiling = values
        .len()
        .max(1)
        .checked_add(20)
        .ok_or(SubstitutionError::InputLimit)?;

    let mut out = String::new();
    let mut consumed = false;
    let src = body.as_str();
    let bytes = src.as_bytes();
    let mut cursor = 0usize;
    let mut segment_start = 0usize;

    while cursor < bytes.len() {
        let Some(rel) = bytes
            .get(cursor..)
            .and_then(|slice| slice.iter().position(|&b| b == b'$'))
        else {
            break;
        };
        let pos = cursor + rel;
        let rest = &src[pos..];

        let mut matched: Option<(usize, &str, bool)> = None;
        for (token, value) in [
            ("${SKILL_DIR}", context.skill_dir),
            ("${SESSION_ID}", context.session_id),
            ("${PACKAGE_ROOT}", context.package_root),
            ("${PACKAGE_DATA}", context.package_data),
        ] {
            if rest.starts_with(token) {
                if let Some(value) = value {
                    matched = Some((token.len(), value, false));
                }
                break;
            }
        }
        if matched.is_none()
            && let Some(tail) = rest.strip_prefix("$ARGUMENTS[")
            && let Some((index, digits)) = parse_index(tail.as_bytes())
            && index < ceiling
            && tail.as_bytes().get(digits) == Some(&b']')
        {
            let value = values.get(index).copied().unwrap_or("");
            matched = Some(("$ARGUMENTS[".len() + digits + 1, value, true));
        }
        if matched.is_none() && rest.starts_with("$ARGUMENTS") {
            matched = Some(("$ARGUMENTS".len(), arguments, true));
        }
        if matched.is_none()
            && let Some((index, digits)) = bytes.get(pos + 1..).and_then(parse_index)
            && index < ceiling
        {
            let value = values.get(index).copied().unwrap_or("");
            matched = Some((1 + digits, value, true));
        }

        if let Some((token_len, replacement, is_arg)) = matched {
            if pos > segment_start {
                push_checked(&mut out, &mut work, &src[segment_start..pos], limits)?;
            }
            push_checked(&mut out, &mut work, replacement, limits)?;
            consumed |= is_arg;
            cursor = pos + token_len;
            segment_start = cursor;
        } else {
            cursor = pos + 1;
        }
    }

    if segment_start < src.len() {
        push_checked(&mut out, &mut work, &src[segment_start..], limits)?;
    }
    if !consumed && !arguments.is_empty() {
        push_checked(&mut out, &mut work, "\n\n**ARGUMENTS:** ", limits)?;
        push_checked(&mut out, &mut work, arguments, limits)?;
    }
    *body = out;
    Ok(())
}

pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Neutralize closing `</skill` tags (case-insensitive) inside rendered skill
/// bodies so untrusted arguments cannot break out of the `<skill>...</skill>`
/// boundary container.
fn escape_skill_closing_tags(body: &str, max: usize) -> Result<String, SubstitutionError> {
    let lower = body.to_ascii_lowercase();
    if !lower.contains("</skill") {
        if body.len() > max {
            return Err(SubstitutionError::OutputLimit);
        }
        return Ok(body.to_owned());
    }
    let mut out = String::new();
    let mut start = 0usize;
    for (pos, _) in lower.match_indices("</skill") {
        let prefix = &body[start..pos];
        let next_len = out
            .len()
            .checked_add(prefix.len())
            .and_then(|n| n.checked_add("&lt;".len()))
            .and_then(|n| n.checked_add("/skill".len()))
            .ok_or(SubstitutionError::OutputLimit)?;
        if next_len > max {
            return Err(SubstitutionError::OutputLimit);
        }
        out.push_str(prefix);
        out.push_str("&lt;");
        out.push_str(&body[pos + 1..pos + "</skill".len()]);
        start = pos + "</skill".len();
    }
    let tail = &body[start..];
    if out.len().checked_add(tail.len()).is_none_or(|n| n > max) {
        return Err(SubstitutionError::OutputLimit);
    }
    out.push_str(tail);
    Ok(out)
}

pub(super) fn build_skill_message_bounded(
    skill: &SkillInfo,
    body: &str,
    max: usize,
) -> Result<String, SubstitutionError> {
    let bytes = [
        skill.name.as_str(),
        skill.description.as_str(),
        skill.path.as_str(),
    ]
    .into_iter()
    .try_fold(0usize, |n, text| {
        text.chars().try_fold(n, |n, ch| {
            n.checked_add(match ch {
                '&' => 5,
                '<' | '>' => 4,
                '\"' | '\'' => 6,
                _ => ch.len_utf8(),
            })
        })
    })
    .ok_or(SubstitutionError::OutputLimit)?;
    let overhead = "<skill name=\"\" description=\"\" path=\"\">\n\n</skill>".len();
    let body_budget = max
        .checked_sub(
            bytes
                .checked_add(overhead)
                .ok_or(SubstitutionError::OutputLimit)?,
        )
        .ok_or(SubstitutionError::OutputLimit)?;
    let safe_body = escape_skill_closing_tags(body, body_budget)?;
    let message = format!(
        "<skill name=\"{}\" description=\"{}\" path=\"{}\">\n{}\n</skill>",
        escape(&skill.name),
        escape(&skill.description),
        escape(&skill.path),
        safe_body
    );
    if message.len() > max {
        return Err(SubstitutionError::OutputLimit);
    }
    Ok(message)
}
