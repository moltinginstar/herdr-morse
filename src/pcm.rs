pub const RATE: usize = 24_000;
pub const UNIT: usize = RATE * 70 / 1000;
pub const MAX_CUE: usize = RATE * 2 * 8;
pub const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const MORSE: [&str; 36] = [
    ".-", "-...", "-.-.", "-..", ".", "..-.", "--.", "....", "..", ".---", "-.-", ".-..", "--",
    "-.", "---", ".--.", "--.-", ".-.", "...", "-", "..-", "...-", ".--", "-..-", "-.--", "--..",
    "-----", ".----", "..---", "...--", "....-", ".....", "-....", "--...", "---..", "----.",
];

pub fn valid_label(label: &str) -> bool {
    !label.is_empty() && label.len() <= 8 && label.bytes().all(|c| ALPHABET.as_bytes().contains(&c))
}

/// The sidebar form of `label`: dits as `•`, dahs as `−`, letters split by spaces.
pub fn code(label: &str) -> String {
    label
        .bytes()
        .filter_map(|c| ALPHABET.bytes().position(|a| a == c))
        .map(|i| MORSE[i].replace('.', "•").replace('-', "−"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The label behind a `$morse` value in either sidebar form. Another
/// machine's Morse may show letters while this one shows code.
pub fn decode(value: &str) -> Option<String> {
    if valid_label(value) {
        return Some(value.to_owned());
    }
    let label: String = value
        .split(' ')
        .map(|letter| {
            let dots = letter.replace('•', ".").replace('−', "-");
            MORSE
                .iter()
                .position(|m| *m == dots)
                .map(|i| ALPHABET.as_bytes()[i] as char)
        })
        .collect::<Option<_>>()?;
    valid_label(&label).then_some(label)
}

/// The pitch, in Hz, of the machine at `position`; 0 is this computer.
///
/// This computer plays C5. Saved machines take the major-chord notes above it
/// first (E, G, high C, high E, high G), which are easy to tell apart, then the
/// remaining scale notes, then the remaining semitones up to C7. Past those,
/// each semitone is split ever finer, so no two machines ever share a pitch.
pub fn note(position: usize) -> f64 {
    440.0 * 2f64.powf((72.0 + semitones(position) - 69.0) / 12.0)
}

/// The note's name, such as `E5`; a pitch between semitones adds its cents.
pub fn note_name(position: usize) -> String {
    const NAMES: [&str; 12] = [
        "C", "C♯", "D", "D♯", "E", "F", "F♯", "G", "G♯", "A", "A♯", "B",
    ];
    let steps = semitones(position);
    let whole = steps.floor() as usize;
    let cents = ((steps - whole as f64) * 100.0).round();
    let name = format!("{}{}", NAMES[whole % 12], 5 + whole / 12);
    if cents > 0.0 {
        format!("{name} +{cents}¢")
    } else {
        name
    }
}

/// Semitones above C5 for the machine at `position`.
fn semitones(position: usize) -> f64 {
    const ORDER: [u8; 25] = [
        0, 4, 7, 12, 16, 19, 2, 5, 9, 11, 14, 17, 21, 23, 1, 3, 6, 8, 10, 13, 15, 18, 20, 22, 24,
    ];
    if let Some(&step) = ORDER.get(position) {
        step as f64
    } else {
        let mut rest = position - ORDER.len();
        let mut parts = 2;
        loop {
            // The new points at this depth: the odd multiples of 1/parts.
            let fresh = 24 * parts / 2;
            if rest < fresh {
                let (semitone, k) = (rest / (parts / 2), rest % (parts / 2));
                break semitone as f64 + (2 * k + 1) as f64 / parts as f64;
            }
            rest -= fresh;
            parts *= 2;
        }
    }
}

pub fn morse(label: &str, pitch: f64) -> Result<Vec<u8>, String> {
    if !valid_label(label) {
        return Err("label must contain 1..8 uppercase A-Z/0-9 characters".into());
    }
    let mut pcm = Vec::new();
    for (letter, c) in label.bytes().enumerate() {
        if letter > 0 {
            pcm.resize(pcm.len() + 3 * UNIT * 2, 0);
        }
        let index = ALPHABET
            .bytes()
            .position(|a| a == c)
            .ok_or("invalid Morse character")?;
        for (symbol, code) in MORSE[index].bytes().enumerate() {
            if symbol > 0 {
                pcm.resize(pcm.len() + UNIT * 2, 0);
            }
            let length = UNIT * if code == b'.' { 1 } else { 3 };
            for sample in 0..length {
                let envelope = (sample as f64 / 120.0)
                    .min((length - 1 - sample) as f64 / 120.0)
                    .min(1.0);
                let phase = std::f64::consts::TAU * pitch * sample as f64 / RATE as f64;
                pcm.extend_from_slice(&((phase.sin() * envelope * 5000.0) as i16).to_le_bytes());
            }
        }
    }
    Ok(pcm)
}

pub fn wav(pcm: &[u8]) -> Vec<u8> {
    let len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(RATE as u32).to_le_bytes());
    out.extend_from_slice(&((RATE * 2) as u32).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

pub fn compose(label: Option<&str>, pitch: f64, cue: &[u8]) -> Result<Vec<u8>, String> {
    let mut pcm = if let Some(label) = label {
        morse(label, pitch)?
    } else {
        Vec::new()
    };
    if !pcm.is_empty() && !cue.is_empty() {
        pcm.resize(pcm.len() + UNIT * 2, 0);
    }
    pcm.extend_from_slice(cue);
    Ok(wav(&pcm))
}

pub fn decode_wav(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let invalid = || "expected bounded mono 24kHz signed 16-bit PCM WAV".to_string();
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(invalid());
    }
    let riff_len = u32::from_le_bytes(bytes[4..8].try_into().map_err(|_| invalid())?) as usize + 8;
    if riff_len > bytes.len() {
        return Err(invalid());
    }
    let mut at = 12;
    let mut format = false;
    let mut data = None;
    while at + 8 <= riff_len {
        let size =
            u32::from_le_bytes(bytes[at + 4..at + 8].try_into().map_err(|_| invalid())?) as usize;
        let start = at + 8;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= riff_len)
            .ok_or_else(invalid)?;
        match &bytes[at..at + 4] {
            b"fmt " => {
                if size < 16
                    || bytes[start..start + 4] != [1, 0, 1, 0]
                    || u32::from_le_bytes(
                        bytes[start + 4..start + 8]
                            .try_into()
                            .map_err(|_| invalid())?,
                    ) != RATE as u32
                    || u32::from_le_bytes(
                        bytes[start + 8..start + 12]
                            .try_into()
                            .map_err(|_| invalid())?,
                    ) != (RATE * 2) as u32
                    || bytes[start + 12..start + 16] != [2, 0, 16, 0]
                {
                    return Err(invalid());
                }
                format = true;
            }
            b"data" => {
                if data.is_some() || size == 0 || size > MAX_CUE || !size.is_multiple_of(2) {
                    return Err(invalid());
                }
                data = Some(bytes[start..end].to_vec());
            }
            _ => {}
        }
        at = end + (size % 2);
    }
    if !format {
        return Err(invalid());
    }
    data.ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alphabet_and_multicharacter_timing() {
        for c in ALPHABET.chars() {
            assert!(!morse(&c.to_string(), note(0)).unwrap().is_empty());
        }
        assert_eq!(morse("AA", note(0)).unwrap().len(), 13 * UNIT * 2);
        assert!(morse("99999999", note(0)).unwrap().len() < 7_000_000);
        for bad in ["", "a", "A B", "AAAAAAAAA", "é"] {
            assert!(morse(bad, note(0)).is_err());
        }
    }
    #[test]
    fn composite_one_unit_gap_preserves_cue_and_has_one_header() {
        let tone = morse("A", note(0)).unwrap();
        let cue = [1, 2, 3, 4];
        let clip = compose(Some("A"), note(0), &cue).unwrap();
        assert_eq!(&clip[44..44 + tone.len()], tone.as_slice());
        assert!(
            clip[44 + tone.len()..44 + tone.len() + UNIT * 2]
                .iter()
                .all(|b| *b == 0)
        );
        assert_eq!(&clip[44 + tone.len() + UNIT * 2..], cue);
        assert_eq!(compose(None, note(0), &cue).unwrap(), wav(&cue));
        assert_eq!(decode_wav(&clip).unwrap().len(), clip.len() - 44);
    }
    #[test]
    fn code_round_trips_every_label() {
        assert_eq!(code("A"), "•−");
        assert_eq!(code("B0"), "−••• −−−−−");
        for c in ALPHABET.chars() {
            let label = format!("{c}{c}");
            assert_eq!(decode(&code(&label)).as_deref(), Some(label.as_str()));
            assert_eq!(decode(&label).as_deref(), Some(label.as_str()));
        }
        for bad in ["", "•−  •", "•−•−•−•−", "a", "• x"] {
            assert_eq!(decode(bad), None, "{bad:?}");
        }
    }
    #[test]
    fn machines_get_chord_notes_first_and_never_share_a_pitch() {
        let hz: Vec<f64> = (0..1000).map(note).collect();
        let named: Vec<u32> = hz[..6].iter().map(|h| h.round() as u32).collect();
        // C5, E5, G5, C6, E6, G6.
        assert_eq!(named, [523, 659, 784, 1047, 1319, 1568]);
        let mut sorted = hz.clone();
        sorted.sort_by(f64::total_cmp);
        assert!(sorted.windows(2).all(|w| w[1] > w[0]));
        assert!(hz.iter().all(|&h| (523.0..=2094.0).contains(&h)));
        let names: Vec<String> = [0, 1, 2, 3, 6, 14, 24, 25].map(note_name).into();
        assert_eq!(
            names,
            ["C5", "E5", "G5", "C6", "D5", "C♯5", "C7", "C5 +50¢"]
        );
    }
    #[test]
    fn decoder_rejects_truncation_wrong_format_and_unbounded_data() {
        assert!(decode_wav(&wav(&[0; 2])[..40]).is_err());
        let mut bad = wav(&[0; 2]);
        bad[24] = 0;
        assert!(decode_wav(&bad).is_err());
        assert!(decode_wav(&wav(&vec![0; MAX_CUE + 2])).is_err());
    }
}
