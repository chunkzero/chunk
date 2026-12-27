use super::take;
use crate::{Decode, Error, Result};

const MAX_DEPTH: u8 = 32;

/// Advances past one anonymous network NBT value, as chat components use.
pub(super) fn skip(input: &mut &[u8]) -> Result<()> {
    let tag = u8::decode(input)?;
    payload(tag, input, 0)
}

fn payload(tag: u8, input: &mut &[u8], depth: u8) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::InvalidCommand);
    }
    let size = match tag {
        1 => 1,
        2 => 2,
        3 | 5 => 4,
        4 | 6 => 8,
        7 => length(input)?,
        8 => usize::from(u16::decode(input)?),
        9 => {
            let element = u8::decode(input)?;
            let count = length(input)?;
            // An end tag has no payload, so only an empty list may hold them.
            if element == 0 && count > 0 {
                return Err(Error::InvalidCommand);
            }
            for _ in 0..count {
                payload(element, input, depth + 1)?;
            }
            return Ok(());
        }
        10 => loop {
            let field = u8::decode(input)?;
            if field == 0 {
                return Ok(());
            }
            let name = usize::from(u16::decode(input)?);
            take(input, name)?;
            payload(field, input, depth + 1)?;
        },
        11 => length(input)?.saturating_mul(4),
        12 => length(input)?.saturating_mul(8),
        _ => return Err(Error::InvalidCommand),
    };
    take(input, size).map(drop)
}

fn length(input: &mut &[u8]) -> Result<usize> {
    usize::try_from(i32::decode(input)?).map_err(|_| Error::InvalidCommand)
}
