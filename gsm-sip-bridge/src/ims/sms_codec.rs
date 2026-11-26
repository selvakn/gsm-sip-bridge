//! The character and address coding both SMS directions share: the GSM 7-bit
//! default alphabet (TS 23.038 §6.2.1) and its septet packing (§6.1.2.1),
//! UCS-2 (§6.2.2), the concatenation User Data Header (TS 23.040
//! §9.2.3.24.1) and semi-octet addresses (TS 23.040 §9.1.2.5, TS 24.011
//! §8.2.5).
//!
//! Split out of `sms_pdu` (which only ever *decoded*) when the bridge started
//! submitting short messages itself (`sms_submit`). Both directions read the
//! same tables here, so a character the decoder renders one way can never be
//! encoded as another — a second, hand-copied alphabet in the encoder is
//! exactly the kind of drift that turns `@` into `¡` on one side only.

/// TS 23.038 §6.2.1: the default alphabet, indexed by septet value. Entry
/// `0x1B` is the escape into [`GSM7_EXTENSION`], not a character.
pub(crate) const GSM7_DEFAULT_ALPHABET: [char; 128] = [
    '@', '£', '$', '¥', 'è', 'é', 'ù', 'ì', 'ò', 'Ç', '\n', 'Ø', 'ø', '\r', 'Å', 'å', 'Δ', '_',
    'Φ', 'Γ', 'Λ', 'Ω', 'Π', 'Ψ', 'Σ', 'Θ', 'Ξ', '\u{1B}', 'Æ', 'æ', 'ß', 'É', ' ', '!', '"', '#',
    '¤', '%', '&', '\'', '(', ')', '*', '+', ',', '-', '.', '/', '0', '1', '2', '3', '4', '5', '6',
    '7', '8', '9', ':', ';', '<', '=', '>', '?', '¡', 'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I',
    'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R', 'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'Ä', 'Ö',
    'Ñ', 'Ü', '§', '¿', 'a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l', 'm', 'n', 'o',
    'p', 'q', 'r', 's', 't', 'u', 'v', 'w', 'x', 'y', 'z', 'ä', 'ö', 'ñ', 'ü', 'à',
];

/// The escape septet that announces an extension-table character.
pub(crate) const GSM7_ESCAPE: u8 = 0x1B;

/// TS 23.038 §6.2.1.1: the extension-table entries real text messages use,
/// as `(septet after the escape, character)`. An escape to anything else is
/// undefined — see [`decode_gsm7_reporting_escapes`] for why that matters.
pub(crate) const GSM7_EXTENSION: [(u8, char); 9] = [
    (0x14, '^'),
    (0x28, '{'),
    (0x29, '}'),
    (0x2F, '\\'),
    (0x3C, '['),
    (0x3D, '~'),
    (0x3E, ']'),
    (0x40, '|'),
    (0x65, '€'),
];

/// TS 23.038 §6.1.2.1: unpack `count` 7-bit septets from octet-packed `data`.
/// A septet's bits can straddle two octets, so each is read as a 7-bit
/// window at bit offset `k * 7` rather than assumed to align to octets.
pub(crate) fn unpack_septets(data: &[u8], count: usize) -> Vec<u8> {
    let mut septets = Vec::with_capacity(count);
    for k in 0..count {
        let bit_offset = k * 7;
        let byte_index = bit_offset / 8;
        let bit_index = bit_offset % 8;
        let Some(&low_byte) = data.get(byte_index) else {
            break;
        };
        let low = u16::from(low_byte) >> bit_index;
        let high = match data.get(byte_index + 1) {
            Some(&b) if bit_index > 0 => u16::from(b) << (8 - bit_index),
            _ => 0,
        };
        septets.push(((low | high) & 0x7F) as u8);
    }
    septets
}

/// The inverse of [`unpack_septets`], starting `fill_bits` zero bits into the
/// stream instead of at bit 0.
///
/// The offset is how a UDH's fill padding looks on the wire (TS 23.040
/// §9.2.3.24): the UDH is whole raw octets, then zero bits up to the next
/// septet boundary, then the text septets. The returned bytes start right
/// after the UDH, so the fill bits are the low bits of the first one.
/// `fill_bits` is below 7 by construction (see [`udh_fill_bits`]).
pub(crate) fn pack_septets(septets: &[u8], fill_bits: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((septets.len() * 7 + fill_bits as usize).div_ceil(8));
    let mut acc: u16 = 0;
    let mut acc_bits = fill_bits;
    for &sep in septets {
        acc |= u16::from(sep & 0x7F) << acc_bits;
        acc_bits += 7;
        while acc_bits >= 8 {
            bytes.push((acc & 0xFF) as u8);
            acc >>= 8;
            acc_bits -= 8;
        }
    }
    if acc_bits > 0 {
        bytes.push((acc & 0xFF) as u8);
    }
    bytes
}

/// How many septets a UDH of `udh_octets` octets (its length octet
/// included) occupies once padded out to a septet boundary — the part of a
/// GSM7 TP-UDL that is not text (TS 23.040 §9.2.3.24).
pub(crate) fn udh_fill_septets(udh_octets: usize) -> usize {
    (udh_octets * 8).div_ceil(7)
}

/// The zero bits between the end of a UDH and the first text septet.
pub(crate) fn udh_fill_bits(udh_octets: usize) -> u32 {
    (udh_fill_septets(udh_octets) * 7 - udh_octets * 8) as u32
}

/// TS 23.038 §6.2.1: decodes septets with the default alphabet and
/// [`GSM7_EXTENSION`]. An escape this doesn't recognise decodes as a space
/// rather than failing the whole message — a wrong character beats losing the
/// rest of the text over it.
pub(crate) fn decode_gsm7(septets: &[u8]) -> String {
    decode_gsm7_reporting_escapes(septets).0
}

/// [`decode_gsm7`] plus whether it met an escape the alphabet does not define.
///
/// A well-formed GSM7 stream only ever escapes into the handful of extension
/// entries in [`GSM7_EXTENSION`], so an undefined one is evidence the bytes
/// were never really septet-packed — which is exactly what
/// `sms_pdu::decode_user_data` needs to tell a genuine 7-bit message from a
/// gateway's unpacked-ASCII one, without resorting to guessing from the
/// text's content.
pub(crate) fn decode_gsm7_reporting_escapes(septets: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(septets.len());
    let mut bad_escape = false;
    let mut chars = septets.iter();
    while let Some(&sep) = chars.next() {
        if sep == GSM7_ESCAPE {
            let ext = chars.next().copied().unwrap_or(0);
            match GSM7_EXTENSION.iter().find(|(code, _)| *code == ext) {
                Some((_, c)) => out.push(*c),
                None => {
                    bad_escape = true;
                    out.push(' ');
                }
            }
        } else {
            out.push(GSM7_DEFAULT_ALPHABET[(sep & 0x7F) as usize]);
        }
    }
    (out, bad_escape)
}

/// The septets one character takes in the GSM 7-bit default alphabet: one
/// for the basic table, two (escape + code) for [`GSM7_EXTENSION`]. `None`
/// when the character has no GSM7 form at all, which is what makes a message
/// fall back to UCS-2.
pub(crate) fn gsm7_septets_for(c: char) -> Option<GsmChar> {
    // The escape slot itself is not a character.
    if c != '\u{1B}' {
        if let Some(pos) = GSM7_DEFAULT_ALPHABET.iter().position(|&a| a == c) {
            return Some(GsmChar::Basic(pos as u8));
        }
    }
    GSM7_EXTENSION
        .iter()
        .find(|(_, ext)| *ext == c)
        .map(|(code, _)| GsmChar::Extended(*code))
}

/// One character's GSM7 form; see [`gsm7_septets_for`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GsmChar {
    Basic(u8),
    Extended(u8),
}

impl GsmChar {
    /// How many septets it occupies.
    pub(crate) fn width(self) -> usize {
        match self {
            GsmChar::Basic(_) => 1,
            GsmChar::Extended(_) => 2,
        }
    }

    /// Appends its septets to `out`.
    pub(crate) fn push_to(self, out: &mut Vec<u8>) {
        match self {
            GsmChar::Basic(s) => out.push(s),
            GsmChar::Extended(s) => {
                out.push(GSM7_ESCAPE);
                out.push(s);
            }
        }
    }
}

/// The whole of `text` as unpacked GSM7 septets, or `None` when any character
/// has no GSM7 form. Test-only: the encoder proper (`sms_submit`) works per
/// character, because a split must not land inside an extension character.
#[cfg(test)]
pub(crate) fn encode_gsm7(text: &str) -> Option<Vec<u8>> {
    let mut septets = Vec::with_capacity(text.len());
    for c in text.chars() {
        gsm7_septets_for(c)?.push_to(&mut septets);
    }
    Some(septets)
}

/// TS 23.038 §6.2.2: UCS-2, i.e. big-endian UTF-16 code units — but real
/// handsets routinely send emoji outside the Basic Multilingual Plane as
/// UTF-16 surrogate pairs over "UCS-2" SMS anyway, despite the strict spec
/// predating surrogates (confirmed live 2026-08-26: every such emoji in a
/// real inbound SMS came through as `U+FFFD` before this combined them). A
/// high surrogate followed by a low surrogate is combined into the code point
/// it encodes (RFC 2781 §2.2); anything else — an unpaired or lone surrogate
/// — becomes `U+FFFD` rather than corrupting the rest of the string.
pub(crate) fn decode_ucs2(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks(2)
        .map(|pair| match pair {
            [hi, lo] => u16::from_be_bytes([*hi, *lo]),
            [hi] => u16::from(*hi) << 8,
            _ => unreachable!(),
        })
        .collect();

    let mut out = String::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let unit = units[i];
        if (0xD800..=0xDBFF).contains(&unit) {
            if let Some(&low) = units.get(i + 1) {
                if (0xDC00..=0xDFFF).contains(&low) {
                    let code =
                        0x10000 + (u32::from(unit) - 0xD800) * 0x400 + (u32::from(low) - 0xDC00);
                    out.push(char::from_u32(code).unwrap_or('\u{FFFD}'));
                    i += 2;
                    continue;
                }
            }
            out.push('\u{FFFD}');
        } else {
            out.push(char::from_u32(u32::from(unit)).unwrap_or('\u{FFFD}'));
        }
        i += 1;
    }
    out
}

/// The encoder's counterpart to [`decode_ucs2`]: big-endian UTF-16, surrogate
/// pairs included, which is what handsets send and what [`decode_ucs2`]
/// reassembles.
pub(crate) fn encode_ucs2(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|u| u.to_be_bytes()).collect()
}

/// A concatenation UDH's own fields (TS 23.040 §9.2.3.24.1): which
/// multi-part message this part belongs to (`reference`, scoped to the
/// sender — not globally unique), its 1-indexed position (`sequence`), and
/// how many parts the message has in total (`total`).
///
/// `reference` is carried as `u16` regardless of which concatenation IEI
/// produced it (`0x00`: an 8-bit reference; `0x08`: 16-bit) so both fit one
/// field — specs/047-offerless-invite-sms-reassembly (SMS-05) needs this
/// value to tell apart two multi-part messages in flight at once from the
/// same sender with the same total part count, which `sequence`/`total`
/// alone cannot do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConcatPart {
    pub reference: u16,
    pub sequence: u8,
    pub total: u8,
}

/// IEI of the concatenation element with an 8-bit reference.
const IEI_CONCAT_8BIT: u8 = 0x00;
/// IEI of the concatenation element with a 16-bit reference.
const IEI_CONCAT_16BIT: u8 = 0x08;

/// Recognises the two concatenation IEIs (TS 23.040 §9.2.3.24.1): `0x00`
/// (8-bit reference) and `0x08` (16-bit reference). Any other IE
/// (national-language shift tables, port addressing, ...) is skipped —
/// this only exists to label multi-part messages, not to act on every IE.
///
/// specs/047-offerless-invite-sms-reassembly (SMS-05): the reference
/// (`ie[0]` for the 8-bit IEI, `ie[0..2]` big-endian for the 16-bit one) is
/// kept, not discarded — reassembly needs it to tell apart two concurrent
/// multi-part messages from the same sender with the same total part count.
pub(crate) fn parse_concatenation_udh(udh: &[u8]) -> Option<ConcatPart> {
    let mut pos = 0;
    while pos + 1 < udh.len() {
        let iei = udh[pos];
        let ie_len = udh[pos + 1] as usize;
        let ie = udh.get(pos + 2..pos + 2 + ie_len)?;
        match iei {
            IEI_CONCAT_8BIT if ie.len() >= 3 => {
                return Some(ConcatPart {
                    reference: ie[0] as u16,
                    total: ie[1],
                    sequence: ie[2],
                })
            }
            IEI_CONCAT_16BIT if ie.len() >= 4 => {
                return Some(ConcatPart {
                    reference: u16::from_be_bytes([ie[0], ie[1]]),
                    total: ie[2],
                    sequence: ie[3],
                })
            }
            _ => {}
        }
        pos += 2 + ie_len;
    }
    None
}

/// The whole User Data Header for one concatenated part, its own length
/// octet (TP-UDHL) first — the inverse of [`parse_concatenation_udh`].
///
/// A reference that fits a byte uses the 8-bit element (6 octets in all,
/// what handsets send); a wider one the 16-bit element (7 octets).
pub(crate) fn encode_concatenation_udh(part: ConcatPart) -> Vec<u8> {
    match u8::try_from(part.reference) {
        Ok(reference) => vec![
            0x05,
            IEI_CONCAT_8BIT,
            0x03,
            reference,
            part.total,
            part.sequence,
        ],
        Err(_) => {
            let [hi, lo] = part.reference.to_be_bytes();
            vec![
                0x06,
                IEI_CONCAT_16BIT,
                0x04,
                hi,
                lo,
                part.total,
                part.sequence,
            ]
        }
    }
}

/// TS 23.040 §9.1.2.5 type-of-address: international number, ISDN plan.
pub(crate) const TOA_INTERNATIONAL: u8 = 0x91;
/// TS 23.040 §9.1.2.5 type-of-address: unknown number type, ISDN plan.
pub(crate) const TOA_UNKNOWN: u8 = 0x81;

/// TS 23.040 §9.1.2.5: bits 6-4 of the type-of-address octet name the
/// numbering scheme; `0b001` is "international", which is the one case
/// worth a display convention (a leading `+`) since everything else is
/// scheme-specific and not safe to assume a format for.
pub(crate) fn decode_address(type_of_address: u8, digit_count: usize, bytes: &[u8]) -> String {
    // Alphanumeric originator (a service name instead of a number): TP-OA is
    // GSM7-packed text, and `digit_count` is a *semi-octet* count that
    // doubles as a septet-count-in-nibbles for this encoding — halve it for
    // the septet count TS 23.040 §9.1.2.5 actually intends.
    if (type_of_address >> 4) & 0x07 == 0b101 {
        let septets = unpack_septets(bytes, digit_count * 4 / 7);
        return decode_gsm7(&septets);
    }

    let mut digits = String::with_capacity(digit_count + 1);
    if (type_of_address >> 4) & 0x07 == 0b001 {
        digits.push('+');
    }
    'outer: for &byte in bytes {
        for nibble in [byte & 0x0F, byte >> 4] {
            if digits.len() >= digit_count + usize::from(digits.starts_with('+')) {
                break 'outer;
            }
            match nibble {
                0..=9 => digits.push((b'0' + nibble) as char),
                0xF => break 'outer,   // fill nibble on an odd digit count
                _ => digits.push('?'), // *, #, a/b/c — not a phone digit
            }
        }
    }
    digits
}

/// Semi-octet (swapped-nibble BCD) form of a digit string, `0xF`-filled on an
/// odd count — the inverse of [`decode_address`]'s digit walk. Callers pass
/// ASCII digits only ([`PhoneNumber::parse`] guarantees it).
pub(crate) fn encode_semi_octets(digits: &str) -> Vec<u8> {
    let nibbles: Vec<u8> = digits
        .bytes()
        .map(|b| b.wrapping_sub(b'0') & 0x0F)
        .collect();
    nibbles
        .chunks(2)
        .map(|pair| match pair {
            [a, b] => (b << 4) | a,
            [a] => 0xF0 | a,
            _ => unreachable!(),
        })
        .collect()
}

/// A number this bridge can address an SMS to, or route one through: digits
/// only, with the type-of-address its leading `+` (or lack of one) implies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PhoneNumber {
    pub(crate) type_of_address: u8,
    pub(crate) digits: String,
}

/// TS 23.040 §9.1.2.5: an address field holds at most 20 digits.
pub(crate) const MAX_ADDRESS_DIGITS: usize = 20;

impl PhoneNumber {
    /// `+<digits>` is international; bare digits are sent as "unknown" type
    /// and left for the network to interpret (national or short code).
    /// Spaces, dashes, dots and parentheses people paste with a number are
    /// ignored; anything else is refused rather than guessed at.
    pub(crate) fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        let (international, rest) = match trimmed.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => (false, trimmed),
        };
        let mut digits = String::with_capacity(rest.len());
        for c in rest.chars() {
            match c {
                '0'..='9' => digits.push(c),
                ' ' | '-' | '.' | '(' | ')' => {}
                _ => return Err(format!("'{c}' is not allowed in a phone number")),
            }
        }
        if digits.is_empty() {
            return Err("the phone number has no digits".into());
        }
        if digits.len() > MAX_ADDRESS_DIGITS {
            return Err(format!(
                "a phone number has at most {MAX_ADDRESS_DIGITS} digits"
            ));
        }
        Ok(Self {
            type_of_address: if international {
                TOA_INTERNATIONAL
            } else {
                TOA_UNKNOWN
            },
            digits,
        })
    }

    pub(crate) fn is_international(&self) -> bool {
        self.type_of_address == TOA_INTERNATIONAL
    }

    /// TP-DA form (TS 23.040 §9.1.2.5): length in *digits*, type, digits.
    pub(crate) fn encode_tp_address(&self) -> Vec<u8> {
        let mut out = vec![self.digits.len() as u8, self.type_of_address];
        out.extend(encode_semi_octets(&self.digits));
        out
    }

    /// RP address form (TS 24.011 §8.2.5.1/8.2.5.2): length in *octets*
    /// (type octet included), type, digits.
    pub(crate) fn encode_rp_address(&self) -> Vec<u8> {
        let digits = encode_semi_octets(&self.digits);
        let mut out = vec![(1 + digits.len()) as u8, self.type_of_address];
        out.extend(digits);
        out
    }

    /// `tel:` URI form (RFC 3966): global numbers only carry a `+`.
    pub(crate) fn tel_uri(&self) -> String {
        if self.is_international() {
            format!("tel:+{}", self.digits)
        } else {
            format!("tel:{}", self.digits)
        }
    }
}

impl std::fmt::Display for PhoneNumber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_international() {
            write!(f, "+{}", self.digits)
        } else {
            f.write_str(&self.digits)
        }
    }
}

/// The service-centre address in an EF_SMSP record (TS 31.102 §4.2.27, laid
/// out as TS 51.011 §10.5.6): `Y` alpha-identifier octets, a
/// parameter-indicators octet, 12 octets of TP-Destination-Address, then 12
/// octets of TS-Service-Centre-Address (RP length-in-octets form), then
/// TP-PID, TP-DCS and TP-VP — `Y + 28` octets in all.
///
/// `None` when the record says the address is absent (indicator bit 2 set,
/// "parameter absent"), the field is unused (`0xFF` length), or it holds no
/// digits a submission could be routed by.
pub(crate) fn smsc_from_smsp_record(record: &[u8]) -> Option<PhoneNumber> {
    const TAIL: usize = 28;
    let alpha = record.len().checked_sub(TAIL)?;
    let indicators = record[alpha];
    if indicators & 0x02 != 0 {
        return None;
    }
    let field = &record[alpha + 13..alpha + 25];
    let len = usize::from(field[0]);
    // At least the type octet and one octet of digits, at most the field.
    if !(2..field.len()).contains(&len) {
        return None;
    }
    let type_of_address = field[1];
    let digits = decode_address(type_of_address, (len - 1) * 2, &field[2..1 + len]);
    PhoneNumber::parse(&digits).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn septet_packing_round_trips_at_every_fill_offset() {
        let septets: Vec<u8> = (0..=0x7F).collect();
        assert_eq!(
            unpack_septets(&pack_septets(&septets, 0), septets.len()),
            septets
        );
        // A header of `udh_octets` raw octets, then the fill, then the text —
        // read back the way the decoder reads it: every septet the length
        // claims, minus the ones the header occupies.
        for udh_octets in 1..=8 {
            let fill_septets = udh_fill_septets(udh_octets);
            let mut stream = vec![0xA5u8; udh_octets];
            stream.extend(pack_septets(&septets, udh_fill_bits(udh_octets)));
            let unpacked = unpack_septets(&stream, fill_septets + septets.len());
            assert_eq!(
                &unpacked[fill_septets..],
                &septets[..],
                "UDH of {udh_octets}"
            );
        }
    }

    /// The classic TS 23.038 worked example: "hellohello" packs to
    /// `E8 32 9B FD 46 97 D9 EC 37`.
    #[test]
    fn packs_the_reference_example() {
        let septets = encode_gsm7("hellohello").unwrap();
        assert_eq!(
            pack_septets(&septets, 0),
            vec![0xE8, 0x32, 0x9B, 0xFD, 0x46, 0x97, 0xD9, 0xEC, 0x37]
        );
    }

    #[test]
    fn every_default_alphabet_character_round_trips() {
        let text: String = GSM7_DEFAULT_ALPHABET
            .iter()
            .filter(|&&c| c != '\u{1B}')
            .collect();
        let septets = encode_gsm7(&text).unwrap();
        assert_eq!(decode_gsm7(&septets), text);
    }

    #[test]
    fn extension_characters_take_two_septets_and_round_trip() {
        let septets = encode_gsm7("€[]").unwrap();
        assert_eq!(septets.len(), 6);
        assert_eq!(decode_gsm7(&septets), "€[]");
        assert_eq!(gsm7_septets_for('€').unwrap().width(), 2);
    }

    #[test]
    fn characters_outside_gsm7_are_refused() {
        assert!(encode_gsm7("Привет").is_none());
        assert!(encode_gsm7("a😀").is_none());
        // The escape slot is not a character a person can type.
        assert!(encode_gsm7("\u{1B}").is_none());
    }

    #[test]
    fn ucs2_encoding_round_trips_through_the_decoder() {
        let text = "Привет 😀";
        let units: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(decode_ucs2(&encode_ucs2(&units)), text);
    }

    #[test]
    fn concatenation_udh_round_trips_for_both_reference_widths() {
        for part in [
            ConcatPart {
                reference: 0xAA,
                sequence: 2,
                total: 3,
            },
            ConcatPart {
                reference: 0x1234,
                sequence: 1,
                total: 2,
            },
        ] {
            let udh = encode_concatenation_udh(part);
            assert_eq!(usize::from(udh[0]) + 1, udh.len());
            assert_eq!(parse_concatenation_udh(&udh[1..]), Some(part));
        }
    }

    #[test]
    fn udh_fill_matches_the_spec_for_the_common_header() {
        // 6 octets (UDHL + 5) = 48 bits → 7 septets, 1 fill bit.
        assert_eq!(udh_fill_septets(6), 7);
        assert_eq!(udh_fill_bits(6), 1);
    }

    #[test]
    fn phone_numbers_parse_and_encode() {
        let n = PhoneNumber::parse("+91 90000-00000").unwrap();
        assert_eq!(n.digits, "919000000000");
        assert!(n.is_international());
        assert_eq!(n.to_string(), "+919000000000");
        assert_eq!(n.tel_uri(), "tel:+919000000000");
        assert_eq!(
            n.encode_tp_address(),
            vec![12, 0x91, 0x19, 0x09, 0x00, 0x00, 0x00, 0x00]
        );
        assert_eq!(
            n.encode_rp_address(),
            vec![7, 0x91, 0x19, 0x09, 0x00, 0x00, 0x00, 0x00]
        );

        let odd = PhoneNumber::parse("12345").unwrap();
        assert_eq!(odd.type_of_address, TOA_UNKNOWN);
        assert_eq!(odd.encode_tp_address(), vec![5, 0x81, 0x21, 0x43, 0xF5]);
        assert_eq!(
            decode_address(odd.type_of_address, 5, &encode_semi_octets("12345")),
            "12345"
        );
    }

    #[test]
    fn malformed_phone_numbers_are_refused() {
        assert!(PhoneNumber::parse("").is_err());
        assert!(PhoneNumber::parse("+").is_err());
        assert!(PhoneNumber::parse("12a4").is_err());
        assert!(PhoneNumber::parse("+123456789012345678901").is_err());
    }

    fn smsp_record(alpha: &[u8], indicators: u8, sca: &[u8]) -> Vec<u8> {
        let mut record = alpha.to_vec();
        record.push(indicators);
        record.extend([0xFF; 12]); // TP-DA unused
        let mut field = sca.to_vec();
        field.resize(12, 0xFF);
        record.extend(field);
        record.extend([0xFF, 0xFF, 0xFF]); // PID, DCS, VP
        record
    }

    #[test]
    fn reads_the_service_centre_from_an_smsp_record() {
        // Indicators 0xFD: only the SC address present (bit 2 clear).
        let sca = PhoneNumber::parse("+919000000000")
            .unwrap()
            .encode_rp_address();
        let record = smsp_record(b"SMSP", 0xFD, &sca);
        assert_eq!(
            smsc_from_smsp_record(&record).map(|n| n.to_string()),
            Some("+919000000000".to_string())
        );
        let no_alpha = smsp_record(&[], 0xFD, &sca);
        assert!(smsc_from_smsp_record(&no_alpha).is_some());
    }

    #[test]
    fn an_absent_or_unused_service_centre_reads_as_none() {
        let sca = PhoneNumber::parse("+919000000000")
            .unwrap()
            .encode_rp_address();
        assert!(smsc_from_smsp_record(&smsp_record(&[], 0xFF, &sca)).is_none());
        assert!(smsc_from_smsp_record(&smsp_record(&[], 0xFD, &[0xFF])).is_none());
        assert!(smsc_from_smsp_record(&[0u8; 10]).is_none());
    }
}
