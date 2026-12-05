//! Line-preserving lexical filtering for the advisory Rust module map.

/// Keeps top-level Rust code lines while masking comments and string contents. This intentionally
/// stays a small lexical filter, not a Rust parser; nested inline modules are omitted because the
/// caller only resolves conventional paths at a source file's module root.
pub(super) fn top_level_module_lines(source: &str) -> Vec<String> {
    let masked = mask_non_code(source);
    let mut brace_depth = 0_usize;
    let mut attribute_depth = 0_usize;
    masked
        .lines()
        .map(|line| {
            let is_top_level = brace_depth == 0;
            let is_top_level_attribute =
                attribute_depth > 0 || (is_top_level && line.trim_start().starts_with("#["));
            if is_top_level_attribute {
                // Preserve attribute delimiters across macro bodies. Still count braces:
                // an attribute and an inline module can start on the same line.
                attribute_depth = remaining_attribute_brackets(line, attribute_depth);
            }
            for byte in line.bytes() {
                match byte {
                    b'{' => brace_depth = brace_depth.saturating_add(1),
                    b'}' => brace_depth = brace_depth.saturating_sub(1),
                    _ => {}
                }
            }
            if is_top_level || is_top_level_attribute {
                line.to_owned()
            } else {
                String::new()
            }
        })
        .collect()
}

/// Split one outer attribute's masked tokens from any following code. The
/// caller starts at "#[" or supplies the depth from earlier lines.
pub(super) fn outer_attribute_prefix(line: &str, mut depth: usize) -> (usize, usize) {
    for (index, byte) in line.bytes().enumerate() {
        match byte {
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return (index + 1, 0);
                }
            }
            _ => {}
        }
    }
    (line.len(), depth)
}

// Strings and comments have already been masked.
fn remaining_attribute_brackets(line: &str, depth: usize) -> usize {
    line.bytes().fold(depth, |remaining, byte| match byte {
        b'[' => remaining + 1,
        b']' => remaining.saturating_sub(1),
        _ => remaining,
    })
}

fn mask_non_code(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut masked = bytes.to_vec();
    let mut index = 0;
    let mut block_comment_depth = 0_usize;
    let mut raw_string_hashes = None;
    let mut in_string = false;
    let mut escaped = false;

    while index < bytes.len() {
        if block_comment_depth > 0 {
            if bytes.get(index..index + 2) == Some(b"/*") {
                mask_range(&mut masked, index, index + 2);
                block_comment_depth += 1;
                index += 2;
            } else if bytes.get(index..index + 2) == Some(b"*/") {
                mask_range(&mut masked, index, index + 2);
                block_comment_depth -= 1;
                index += 2;
            } else {
                mask_byte(&mut masked, index);
                index += 1;
            }
            continue;
        }

        if let Some(hash_count) = raw_string_hashes {
            if bytes[index] == b'"'
                && bytes
                    .get(index + 1..index + 1 + hash_count)
                    .is_some_and(|hashes| hashes.iter().all(|byte| *byte == b'#'))
            {
                mask_range(&mut masked, index, index + hash_count + 1);
                raw_string_hashes = None;
                index += hash_count + 1;
            } else {
                mask_byte(&mut masked, index);
                index += 1;
            }
            continue;
        }

        if in_string {
            let byte = bytes[index];
            mask_byte(&mut masked, index);
            index += 1;
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }

        if bytes.get(index..index + 2) == Some(b"//") {
            let end = bytes[index..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |offset| index + offset);
            mask_range(&mut masked, index, end);
            index = end;
        } else if bytes.get(index..index + 2) == Some(b"/*") {
            mask_range(&mut masked, index, index + 2);
            block_comment_depth = 1;
            index += 2;
        } else if let Some((prefix_len, hash_count)) = raw_string_start(bytes, index) {
            mask_range(&mut masked, index, index + prefix_len);
            raw_string_hashes = Some(hash_count);
            index += prefix_len;
        } else if bytes[index] == b'"' {
            mask_byte(&mut masked, index);
            in_string = true;
            escaped = false;
            index += 1;
        } else if bytes[index] == b'\'' {
            if let Some(end) = character_literal_end(bytes, index) {
                mask_range(&mut masked, index, end);
                index = end;
            } else {
                index += 1;
            }
        } else {
            index += 1;
        }
    }

    // All masked ranges replace complete UTF-8 spans and preserve line endings.
    String::from_utf8(masked).expect("masking preserves valid UTF-8")
}

fn raw_string_start(bytes: &[u8], index: usize) -> Option<(usize, usize)> {
    let raw_index = match bytes.get(index) {
        Some(b'r') => index,
        Some(b'b' | b'c') if bytes.get(index + 1) == Some(&b'r') => index + 1,
        _ => return None,
    };
    if index > 0 && (bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_') {
        return None;
    }
    let mut quote_index = raw_index + 1;
    while bytes.get(quote_index) == Some(&b'#') {
        quote_index += 1;
    }
    if bytes.get(quote_index) != Some(&b'"') {
        return None;
    }
    Some((quote_index + 1 - index, quote_index - raw_index - 1))
}

fn character_literal_end(bytes: &[u8], quote_index: usize) -> Option<usize> {
    let mut character_index = quote_index + 1;
    let first = *bytes.get(character_index)?;
    if first == b'\n' || first == b'\r' {
        return None;
    }
    if first == b'\\' {
        character_index += 1;
        match bytes.get(character_index)? {
            b'u' if bytes.get(character_index + 1) == Some(&b'{') => {
                character_index += 2;
                let mut digit_count = 0;
                while bytes
                    .get(character_index)
                    .is_some_and(u8::is_ascii_hexdigit)
                    && digit_count < 6
                {
                    character_index += 1;
                    digit_count += 1;
                }
                if digit_count == 0 || bytes.get(character_index) != Some(&b'}') {
                    return None;
                }
                character_index += 1;
            }
            b'x' if bytes
                .get(character_index + 1..character_index + 3)
                .is_some_and(|digits| digits.iter().all(u8::is_ascii_hexdigit)) =>
            {
                character_index += 3;
            }
            b'x' => return None,
            _ => character_index += 1,
        }
    } else {
        character_index += if first < 0x80 {
            1
        } else if first & 0b1110_0000 == 0b1100_0000 {
            2
        } else if first & 0b1111_0000 == 0b1110_0000 {
            3
        } else {
            4
        };
    }
    (bytes.get(character_index) == Some(&b'\'')).then_some(character_index + 1)
}

fn mask_range(masked: &mut [u8], start: usize, end: usize) {
    for index in start..end {
        mask_byte(masked, index);
    }
}

fn mask_byte(masked: &mut [u8], index: usize) {
    if !matches!(masked[index], b'\n' | b'\r') {
        masked[index] = b' ';
    }
}

#[cfg(test)]
mod tests {
    use super::character_literal_end;

    #[test]
    fn character_literal_escape_checks_hex_digit_boundaries() {
        assert_eq!(character_literal_end(b"'\\u{not_hex}'", 0), None);
        assert_eq!(character_literal_end(b"'\\u{1234567}'", 0), None);
        assert_eq!(character_literal_end(b"'\\u{123456}'", 0), Some(12));
    }
}
