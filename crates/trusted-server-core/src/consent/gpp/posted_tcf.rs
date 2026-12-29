//! Structural checks matching `iab_gpp` 0.1.2's TCF sections. The dependency
//! materializes every ID in every range before collecting sets. A snapshot
//! needs only the decode result, so walk the encoded entries once instead.

use iab_gpp::sections::SectionId;

pub(super) fn validate(id: SectionId, section: &str) -> Option<()> {
    // EU v1 reads a single stream, even if it contains a dot.
    if id == SectionId::TcfEuV1 {
        return Bits::core(section, 1, 156)?.vendors(true);
    }

    let mut segments = section.split('.');
    let eu = id == SectionId::TcfEuV2;
    let mut core = if eu {
        Bits::core(segments.next()?, 2, 213)?
    } else {
        Bits::core(segments.next()?, 1, 199)?
    };
    core.vendors(false)?;
    core.vendors(false)?;
    // Canada treats any error reading the final restrictions as an empty
    // list. Only EU v2 requires them for acceptance.
    if eu {
        for _ in 0..core.read(12)? {
            core.skip(8)?;
            core.vendors(false)?;
        }
    }

    let mut seen = 0_u8;
    for segment in segments {
        let mut bits = Bits::new(segment);
        let kind = bits.read(3)?;
        if seen & (1 << kind) != 0 {
            return None;
        }
        seen |= 1 << kind;
        match kind {
            1 | 2 if eu => bits.vendors(false)?,
            1 => bits.canadian_disclosures()?,
            3 => {
                bits.skip(48)?;
                let custom_purposes = bits.read(6)?;
                bits.skip(2 * custom_purposes)?;
            }
            _ => return None,
        }
    }
    Some(())
}

struct Bits<'a> {
    encoded: &'a [u8],
    position: usize,
    limit: usize,
}

impl<'a> Bits<'a> {
    fn new(segment: &'a str) -> Self {
        // The posted character filter leaves only '.' and '=' outside the
        // URL-safe alphabet. The dependency reads whole bytes lazily. EOF
        // pads a partial byte, while an invalid character interrupts it.
        let end = segment.find(['.', '=']).unwrap_or(segment.len());
        let limit = if end == segment.len() {
            (end * 6).next_multiple_of(8)
        } else {
            end * 6 / 8 * 8
        };
        Self {
            encoded: &segment.as_bytes()[..end],
            position: 0,
            limit,
        }
    }

    fn core(segment: &'a str, version: usize, vendor_offset: usize) -> Option<Self> {
        let mut bits = Self::new(segment);
        if bits.read(6)? != version {
            return None;
        }
        bits.skip(vendor_offset - 6)?;
        Some(bits)
    }

    fn skip(&mut self, width: usize) -> Option<()> {
        self.position += width;
        (self.position <= self.limit).then_some(())
    }

    fn read(&mut self, width: usize) -> Option<usize> {
        let start = self.position;
        self.skip(width)?;
        let mut result = 0;
        for bit in start..self.position {
            let value = match self.encoded.get(bit / 6).copied() {
                Some(c @ b'A'..=b'Z') => c - b'A',
                Some(c @ b'a'..=b'z') => c - b'a' + 26,
                Some(c @ b'0'..=b'9') => c - b'0' + 52,
                Some(b'-') => 62,
                Some(b'_') => 63,
                None => 0,
                _ => return None,
            };
            result = (result << 1) | usize::from((value >> (5 - bit % 6)) & 1);
        }
        Some(result)
    }

    fn vendors(&mut self, eu_v1: bool) -> Option<()> {
        let maximum = self.read(16)?;
        if self.read(1)? == 0 {
            return self.skip(maximum);
        }
        if eu_v1 {
            // Default consent precedes the exception list.
            self.skip(1)?;
        }
        for _ in 0..self.read(12)? {
            let grouped = self.read(1)?;
            self.skip(if grouped == 1 { 32 } else { 16 })?;
        }
        Some(())
    }

    fn canadian_disclosures(&mut self) -> Option<()> {
        if self.read(1)? == 0 {
            let length = self.read(16)?;
            return self.skip(length);
        }
        // A singleton has one Fibonacci code, a group has two. Each ends
        // at the first pair of consecutive one bits.
        for _ in 0..self.read(12)? {
            let grouped = self.read(1)?;
            for _ in 0..=grouped {
                let mut previous = 0;
                loop {
                    let bit = self.read(1)?;
                    if previous == 1 && bit == 1 {
                        break;
                    }
                    previous = bit;
                }
            }
        }
        Some(())
    }
}
