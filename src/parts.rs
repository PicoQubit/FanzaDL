use std::collections::BTreeSet;

use anyhow::{Result, bail};

pub fn parse_part_selection(spec: &str, total_parts: u32) -> Result<Vec<u32>> {
    if total_parts == 0 {
        bail!("Content has no available parts");
    }

    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed == "*" || trimmed.eq_ignore_ascii_case("all") {
        return Ok((1..=total_parts).collect());
    }

    let mut selected = BTreeSet::new();

    for raw_token in trimmed.split(',') {
        let token = raw_token.trim();
        if token.is_empty() {
            bail!("Invalid part specification '{spec}': empty segment near comma");
        }

        if token == "*" || token.eq_ignore_ascii_case("all") {
            selected.extend(1..=total_parts);
            continue;
        }

        if let Some((start_str, end_str)) = token.split_once('-') {
            if end_str.contains('-') {
                bail!("Invalid part range '{token}': expected 'start-end' (e.g. 1-3)");
            }
            let start = parse_part_number(start_str.trim(), token, total_parts)?;
            let end = parse_part_number(end_str.trim(), token, total_parts)?;
            if start > end {
                bail!("Invalid part range '{token}': start ({start}) must be <= end ({end})");
            }
            selected.extend(start..=end);
        } else {
            let part = parse_part_number(token, token, total_parts)?;
            selected.insert(part);
        }
    }

    Ok(selected.into_iter().collect())
}

fn parse_part_number(num_str: &str, token: &str, total_parts: u32) -> Result<u32> {
    if num_str.is_empty() {
        bail!("Invalid part '{token}': expected a part number between 1 and {total_parts}");
    }
    let part: u32 = num_str.parse().map_err(|_| {
        anyhow::anyhow!("Invalid part '{token}': '{num_str}' is not a positive integer")
    })?;
    if part == 0 || part > total_parts {
        bail!("Part {part} is out of range (valid parts: 1..={total_parts})");
    }
    Ok(part)
}
