//! Redis command lines as `redis-cli` reads them, shared by the driver and
//! the write guard so both see the same command.

/// Split a command line into its arguments as `redis-cli` does. Double
/// quotes take the escapes `\n \r \t \b \a \xHH` and `\` before any other
/// character, single quotes only `\'`. A closing quote must end the
/// argument. Arguments are bytes, since `\xHH` can spell any byte. `None`
/// when a quote is not closed or a closing quote does not end its argument.
pub fn arguments(line: &str) -> Option<Vec<Vec<u8>>> {
    let bytes = line.as_bytes();
    let mut position = 0;
    let mut args = Vec::new();
    loop {
        while position < bytes.len() && bytes[position].is_ascii_whitespace() {
            position += 1;
        }
        if position >= bytes.len() {
            return Some(args);
        }
        let mut current = Vec::new();
        let mut in_double = false;
        let mut in_single = false;
        loop {
            let Some(&byte) = bytes.get(position) else {
                if in_double || in_single {
                    return None;
                }
                break;
            };
            if in_double {
                match byte {
                    b'\\'
                        if position + 3 < bytes.len()
                            && bytes[position + 1] == b'x'
                            && bytes[position + 2].is_ascii_hexdigit()
                            && bytes[position + 3].is_ascii_hexdigit() =>
                    {
                        let digits = &line[position + 2..position + 4];
                        current.push(u8::from_str_radix(digits, 16).ok()?);
                        position += 3;
                    }
                    b'\\' if position + 1 < bytes.len() => {
                        position += 1;
                        current.push(match bytes[position] {
                            b'n' => b'\n',
                            b'r' => b'\r',
                            b't' => b'\t',
                            b'b' => 0x08,
                            b'a' => 0x07,
                            other => other,
                        });
                    }
                    b'"' => {
                        if bytes
                            .get(position + 1)
                            .is_some_and(|next| !next.is_ascii_whitespace())
                        {
                            return None;
                        }
                        position += 1;
                        break;
                    }
                    other => current.push(other),
                }
            } else if in_single {
                match byte {
                    b'\\' if bytes.get(position + 1) == Some(&b'\'') => {
                        position += 1;
                        current.push(b'\'');
                    }
                    b'\'' => {
                        if bytes
                            .get(position + 1)
                            .is_some_and(|next| !next.is_ascii_whitespace())
                        {
                            return None;
                        }
                        position += 1;
                        break;
                    }
                    other => current.push(other),
                }
            } else {
                match byte {
                    byte if byte.is_ascii_whitespace() => break,
                    b'"' => in_double = true,
                    b'\'' => in_single = true,
                    other => current.push(other),
                }
            }
            position += 1;
        }
        args.push(current);
    }
}
