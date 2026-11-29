//! Encodes a text into the **SMS-SUBMIT** TPDUs (TS 23.040
//! §9.2.2.2) that carry it to the service centre, splitting a long text into
//! a concatenated message (TS 23.040 §9.2.3.24.1) the way a handset does.
//!
//! The encoding half of `sms_pdu`'s decoder, built on the same `sms_codec`
//! tables. The RP-layer envelope around each TPDU is
//! `sms_pdu::build_rp_data_submit`; queuing, sending and retrying the parts is
//! `ims::agent::sms_outbound`.
//!
//! # Choosing the coding and the split
//!
//! TS 23.038 §6.2.1 first: the text goes as packed GSM 7-bit when every
//! character has a GSM7 form, and as UCS-2 otherwise — one character outside
//! the alphabet makes the whole message UCS-2, as on a handset. The capacity
//! of one TP-UD is 140 octets (TS 23.040 §9.2.3.16), so:
//!
//! | coding | one part   | each part of a concatenated message |
//! |--------|------------|-------------------------------------|
//! | GSM7   | 160 septets | 153 septets (7 go to the 6-octet UDH) |
//! | UCS-2  | 70 units   | 67 units (6 octets of UDH)          |
//!
//! A split never separates the two septets of an extension character
//! (TS 23.038 §6.2.1.1: the escape and its code must arrive together) nor
//! the two halves of a UTF-16 surrogate pair — either would leave both parts
//! with an undecodable fragment.

use super::sms_codec::{
    encode_concatenation_udh, encode_ucs2, gsm7_septets_for, pack_septets, udh_fill_bits,
    udh_fill_septets, ConcatPart, PhoneNumber,
};

/// GSM7 septets in a message that fits one SMS.
pub(crate) const GSM7_SINGLE_SEPTETS: usize = 160;
/// GSM7 text septets per part of a concatenated message: 160 minus the 7
/// septets an 8-bit-reference concatenation UDH occupies.
pub(crate) const GSM7_CONCAT_SEPTETS: usize = 153;
/// UTF-16 units in a UCS-2 message that fits one SMS (140 octets).
pub(crate) const UCS2_SINGLE_UNITS: usize = 70;
/// UTF-16 units per part of a concatenated UCS-2 message: (140 - 6) / 2.
pub(crate) const UCS2_CONCAT_UNITS: usize = 67;
/// TS 23.040 §9.2.3.24.1: the total-parts field is one octet.
pub(crate) const MAX_CONCAT_PARTS: usize = 255;

/// TP-DCS (TS 23.038 §4, general data coding group, no class).
const DCS_GSM7: u8 = 0x00;
const DCS_UCS2: u8 = 0x08;

/// One part's text, already in its coding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PartText {
    /// Unpacked GSM7 septets.
    Gsm7(Vec<u8>),
    /// UTF-16 code units, sent big-endian.
    Ucs2(Vec<u16>),
}

/// One SMS-SUBMIT's worth of a message: its text and, for a concatenated
/// message, which part it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SubmitPart {
    pub(crate) text: PartText,
    pub(crate) concat: Option<ConcatPart>,
}

/// Splits `text` into the parts it is sent as. `reference` is the
/// concatenation reference every part of a multi-part message carries; it is
/// unused (and costs nothing) for a message that fits one SMS.
pub(crate) fn split_text(text: &str, reference: u8) -> Result<Vec<SubmitPart>, String> {
    if text.is_empty() {
        return Err("the message is empty".into());
    }
    let chunks = match gsm7_chunks(text) {
        Some(chunks) => chunks.into_iter().map(PartText::Gsm7).collect::<Vec<_>>(),
        None => ucs2_chunks(text)
            .into_iter()
            .map(PartText::Ucs2)
            .collect::<Vec<_>>(),
    };
    if chunks.len() > MAX_CONCAT_PARTS {
        return Err(format!(
            "the message would need {} parts; at most {MAX_CONCAT_PARTS} are possible",
            chunks.len()
        ));
    }
    let total = chunks.len() as u8;
    Ok(chunks
        .into_iter()
        .enumerate()
        .map(|(i, text)| SubmitPart {
            text,
            concat: (total > 1).then_some(ConcatPart {
                reference: u16::from(reference),
                sequence: i as u8 + 1,
                total,
            }),
        })
        .collect())
}

/// The GSM7 septets of `text` in parts, or `None` when some character has no
/// GSM7 form.
fn gsm7_chunks(text: &str) -> Option<Vec<Vec<u8>>> {
    let chars = text
        .chars()
        .map(gsm7_septets_for)
        .collect::<Option<Vec<_>>>()?;
    let total: usize = chars.iter().map(|c| c.width()).sum();
    let limit = if total <= GSM7_SINGLE_SEPTETS {
        GSM7_SINGLE_SEPTETS
    } else {
        GSM7_CONCAT_SEPTETS
    };
    let mut chunks = Vec::new();
    let mut current = Vec::with_capacity(limit);
    for c in chars {
        // An extension character never straddles two parts.
        if current.len() + c.width() > limit {
            chunks.push(std::mem::take(&mut current));
        }
        c.push_to(&mut current);
    }
    chunks.push(current);
    Some(chunks)
}

/// The UTF-16 units of `text` in parts.
fn ucs2_chunks(text: &str) -> Vec<Vec<u16>> {
    let total = text.encode_utf16().count();
    let limit = if total <= UCS2_SINGLE_UNITS {
        UCS2_SINGLE_UNITS
    } else {
        UCS2_CONCAT_UNITS
    };
    let mut chunks = Vec::new();
    let mut current: Vec<u16> = Vec::with_capacity(limit);
    let mut buf = [0u16; 2];
    for c in text.chars() {
        // A surrogate pair is one character: it never straddles two parts.
        let units = c.encode_utf16(&mut buf);
        if current.len() + units.len() > limit {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(units);
    }
    chunks.push(current);
    chunks
}

/// The SMS-SUBMIT TPDU for one part (TS 23.040 §9.2.2.2).
///
/// - `tp_mr` — TP-Message-Reference (§9.2.3.6), one per submitted part. A
///   retransmission of the same part keeps it, so the SC can recognise the
///   copy.
/// - `reject_duplicates` — TP-RD (§9.2.3.25). Set on a retransmission: if
///   the SC already took an earlier copy (only our acknowledgement was lost),
///   it refuses this one with TP-FCS `0xC5` instead of delivering the text
///   twice, and the caller reads that as confirmation.
/// - `status_report` — TP-SRR (§9.2.3.5): ask the SC for an
///   SMS-STATUS-REPORT on this part once it is delivered or given up on
///   (`[sms].request_status_reports`).
///
/// No validity period (TP-VPF 00: the SC's default), no reply path.
pub(crate) fn encode_sms_submit(
    part: &SubmitPart,
    destination: &PhoneNumber,
    tp_mr: u8,
    reject_duplicates: bool,
    status_report: bool,
) -> Vec<u8> {
    let udh = part.concat.map(encode_concatenation_udh);
    // First octet: TP-MTI 01 (SMS-SUBMIT), TP-RD bit 2, TP-VPF 00, TP-SRR
    // bit 5, TP-UDHI bit 6, TP-RP 0.
    let mut first = 0x01;
    if reject_duplicates {
        first |= 0x04;
    }
    if status_report {
        first |= 0x20;
    }
    if udh.is_some() {
        first |= 0x40;
    }
    let mut tpdu = vec![first, tp_mr];
    tpdu.extend(destination.encode_tp_address());
    tpdu.push(0x00); // TP-PID: plain short message
    let udh_octets = udh.as_ref().map_or(0, Vec::len);
    match &part.text {
        PartText::Gsm7(septets) => {
            tpdu.push(DCS_GSM7);
            // TP-UDL counts septets, the UDH's padded-out septets included.
            let fill_septets = if udh_octets > 0 {
                udh_fill_septets(udh_octets)
            } else {
                0
            };
            tpdu.push((fill_septets + septets.len()) as u8);
            if let Some(udh) = &udh {
                tpdu.extend_from_slice(udh);
            }
            let fill_bits = if udh_octets > 0 {
                udh_fill_bits(udh_octets)
            } else {
                0
            };
            tpdu.extend(pack_septets(septets, fill_bits));
        }
        PartText::Ucs2(units) => {
            tpdu.push(DCS_UCS2);
            // TP-UDL counts octets for UCS-2.
            tpdu.push((udh_octets + units.len() * 2) as u8);
            if let Some(udh) = &udh {
                tpdu.extend_from_slice(udh);
            }
            tpdu.extend(encode_ucs2(units));
        }
    }
    tpdu
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ims::sms_codec::{decode_gsm7, decode_ucs2, unpack_septets};

    fn dest() -> PhoneNumber {
        PhoneNumber::parse("+919000000001").unwrap()
    }

    /// Reads a TPDU this module built back into (concat, text), independently
    /// of the encoder's own bookkeeping: the same walk the SMS-DELIVER
    /// decoder makes, from the SMS-SUBMIT field layout.
    fn read_back(tpdu: &[u8]) -> (Option<ConcatPart>, String) {
        let udhi = tpdu[0] & 0x40 != 0;
        let da_digits = usize::from(tpdu[2]);
        let mut pos = 4 + da_digits.div_ceil(2);
        pos += 1; // TP-PID
        let dcs = tpdu[pos];
        pos += 1;
        let udl = usize::from(tpdu[pos]);
        pos += 1;
        let ud = &tpdu[pos..];
        let (concat, udh_octets) = if udhi {
            let udhl = usize::from(ud[0]);
            (
                crate::ims::sms_codec::parse_concatenation_udh(&ud[1..1 + udhl]),
                1 + udhl,
            )
        } else {
            (None, 0)
        };
        let text = if dcs == DCS_UCS2 {
            assert_eq!(ud.len(), udl, "UCS-2 TP-UDL counts every octet");
            decode_ucs2(&ud[udh_octets..])
        } else {
            let fill = if udh_octets > 0 {
                udh_fill_septets(udh_octets)
            } else {
                0
            };
            decode_gsm7(&unpack_septets(ud, udl)[fill..])
        };
        (concat, text)
    }

    fn reassemble(text: &str) -> (Vec<SubmitPart>, String) {
        let parts = split_text(text, 0x42).unwrap();
        let joined = parts
            .iter()
            .map(|p| read_back(&encode_sms_submit(p, &dest(), 7, false, false)).1)
            .collect();
        (parts, joined)
    }

    #[test]
    fn a_short_gsm7_text_is_one_part_without_a_udh() {
        let parts = split_text("Hello", 1).unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].concat, None);
        let tpdu = encode_sms_submit(&parts[0], &dest(), 0x10, false, false);
        // SMS-SUBMIT, TP-MR, TP-DA (12 digits, international), PID, DCS, UDL.
        assert_eq!(&tpdu[..4], &[0x01, 0x10, 12, 0x91]);
        assert_eq!(&tpdu[10..13], &[0x00, DCS_GSM7, 5]);
        assert_eq!(read_back(&tpdu), (None, "Hello".to_string()));
    }

    #[test]
    fn exactly_160_gsm7_septets_still_fit_one_part() {
        let text = "a".repeat(GSM7_SINGLE_SEPTETS);
        let (parts, joined) = reassemble(&text);
        assert_eq!(parts.len(), 1);
        assert_eq!(joined, text);
    }

    #[test]
    fn a_long_gsm7_text_splits_into_153_septet_parts() {
        let text = "b".repeat(GSM7_SINGLE_SEPTETS + 1);
        let (parts, joined) = reassemble(&text);
        assert_eq!(parts.len(), 2);
        assert_eq!(joined, text);
        for (i, part) in parts.iter().enumerate() {
            let concat = part.concat.unwrap();
            assert_eq!(concat.reference, 0x42);
            assert_eq!(concat.total, 2);
            assert_eq!(usize::from(concat.sequence), i + 1);
        }
        let PartText::Gsm7(first) = &parts[0].text else {
            panic!("GSM7 text must stay GSM7");
        };
        assert_eq!(first.len(), GSM7_CONCAT_SEPTETS);
        // The full TP-UD of a full part is exactly 140 octets.
        let tpdu = encode_sms_submit(&parts[0], &dest(), 1, false, false);
        assert_eq!(tpdu[12], 160);
        assert_eq!(tpdu.len() - 13, 140);
    }

    #[test]
    fn an_extension_character_is_never_split_across_parts() {
        // 152 plain septets, then '€' (two septets) would end at 154 > 153.
        let text = format!("{}€{}", "c".repeat(152), "d".repeat(10));
        let (parts, joined) = reassemble(&text);
        assert_eq!(joined, text);
        let PartText::Gsm7(first) = &parts[0].text else {
            panic!("GSM7 text must stay GSM7");
        };
        assert_eq!(first.len(), 152);
        assert_ne!(first.last(), Some(&0x1B));
    }

    #[test]
    fn non_gsm7_text_goes_as_ucs2() {
        let text = "Привет, мир";
        let (parts, joined) = reassemble(text);
        assert_eq!(parts.len(), 1);
        assert!(matches!(parts[0].text, PartText::Ucs2(_)));
        assert_eq!(joined, text);
    }

    #[test]
    fn a_long_ucs2_text_splits_into_67_unit_parts() {
        let text = "ж".repeat(UCS2_SINGLE_UNITS + 1);
        let (parts, joined) = reassemble(&text);
        assert_eq!(parts.len(), 2);
        assert_eq!(joined, text);
        let PartText::Ucs2(first) = &parts[0].text else {
            panic!("UCS-2 text must stay UCS-2");
        };
        assert_eq!(first.len(), UCS2_CONCAT_UNITS);
        let tpdu = encode_sms_submit(&parts[0], &dest(), 1, false, false);
        assert_eq!(tpdu.len() - 13, 140);
    }

    #[test]
    fn a_surrogate_pair_is_never_split_across_parts() {
        // 66 units, then an emoji (2 units) would end at 68 > 67.
        let text = format!("{}😀{}", "ж".repeat(66), "ж".repeat(10));
        let (parts, joined) = reassemble(&text);
        assert_eq!(joined, text);
        let PartText::Ucs2(first) = &parts[0].text else {
            panic!("UCS-2 text must stay UCS-2");
        };
        assert_eq!(first.len(), 66);
    }

    /// The part counts the web UI's estimate (`webui/assets/app.js`,
    /// `smsSplit`) must show for the same texts: whole characters per part,
    /// so a text of extension characters or emoji needs more parts than its
    /// total divided by 153 or 67 (PR review, 2026-11-29).
    #[test]
    fn the_part_count_follows_whole_characters() {
        let emoji = "\u{1F600}";
        for (text, parts) in [
            ("a".repeat(160), 1),
            ("a".repeat(161), 2),
            ("^".repeat(80), 1),
            // 306 septets, 76 extension characters per part: 76 + 76 + 1.
            ("^".repeat(153), 3),
            ("\u{44F}".repeat(70), 1),
            ("\u{44F}".repeat(71), 2),
            (emoji.repeat(35), 1),
            // 134 units, 33 emoji per part: 33 + 33 + 1.
            (emoji.repeat(67), 3),
        ] {
            assert_eq!(
                split_text(&text, 0).unwrap().len(),
                parts,
                "{} chars",
                text.chars().count()
            );
        }
    }

    #[test]
    fn a_retransmission_sets_reject_duplicates_and_keeps_its_reference() {
        let parts = split_text("Hi", 0).unwrap();
        let first = encode_sms_submit(&parts[0], &dest(), 9, false, false);
        let again = encode_sms_submit(&parts[0], &dest(), 9, true, false);
        assert_eq!(first[0] & 0x04, 0);
        assert_eq!(again[0] & 0x04, 0x04);
        assert_eq!(first[1], again[1]);
        assert_eq!(&first[2..], &again[2..]);
    }

    #[test]
    fn a_status_report_is_requested_by_tp_srr_alone() {
        let parts = split_text("Hi", 0).unwrap();
        let plain = encode_sms_submit(&parts[0], &dest(), 9, false, false);
        let asked = encode_sms_submit(&parts[0], &dest(), 9, false, true);
        assert_eq!(plain[0] & 0x20, 0);
        assert_eq!(asked[0], plain[0] | 0x20);
        assert_eq!(&plain[1..], &asked[1..]);
    }

    #[test]
    fn empty_and_oversized_texts_are_refused() {
        assert!(split_text("", 0).is_err());
        let too_long = "e".repeat(GSM7_CONCAT_SEPTETS * MAX_CONCAT_PARTS + 1);
        assert!(split_text(&too_long, 0).is_err());
    }
}
