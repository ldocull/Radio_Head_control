//! What WSJT-X (and JTDX, JS8Call and others like it) reports by UDP: the station it is set to
//! work, and contacts it has logged. Big-endian QDataStream fields; text is a length and that
//! many bytes of UTF-8, length 0xFFFFFFFF for none.

const MAGIC: u32 = 0xADBC_CBDA;

#[derive(Clone, Debug, PartialEq)]
pub enum Report {
    /// Its state: mode ("FT8") and the call in its DX Call box ("" = empty)
    Status { mode: String, dx_call: String },
    /// A contact was logged: one ADIF record, without the file header
    Logged { adif: String },
    Other,
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn text(&mut self) -> Option<String> {
        match self.u32()? {
            u32::MAX => Some(String::new()),
            n => self.take(n as usize).map(|b| String::from_utf8_lossy(b).trim().to_string()),
        }
    }
}

/// None when it is not such a message.
pub fn parse(packet: &[u8]) -> Option<Report> {
    let mut f = Fields(packet);
    if f.u32()? != MAGIC {
        return None;
    }
    let _schema = f.u32()?;
    let kind = f.u32()?;
    let _id = f.text()?;
    Some(match kind {
        1 => {
            f.take(8)?; // dial frequency
            Report::Status { mode: f.text()?, dx_call: f.text()?.to_ascii_uppercase() }
        }
        12 => Report::Logged { adif: one_record(&f.text()?) },
        _ => Report::Other,
    })
}

/// The record after an ADIF header, on one line
fn one_record(adif: &str) -> String {
    let from = adif.to_ascii_uppercase().find("<EOH>").map_or(0, |i| i + 5);
    adif[from..].split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
pub mod tests {
    use super::*;

    fn text(v: &mut Vec<u8>, s: &str) {
        v.extend((s.len() as u32).to_be_bytes());
        v.extend(s.as_bytes());
    }

    fn head(kind: u32) -> Vec<u8> {
        let mut v = Vec::new();
        for n in [MAGIC, 2, kind] {
            v.extend(n.to_be_bytes());
        }
        text(&mut v, "WSJT-X");
        v
    }

    /// A status message as WSJT-X sends it
    pub fn status(mode: &str, dx_call: &str) -> Vec<u8> {
        let mut v = head(1);
        v.extend(14_074_000u64.to_be_bytes());
        text(&mut v, mode);
        text(&mut v, dx_call);
        text(&mut v, "-12");
        text(&mut v, mode);
        v.extend([0, 0, 1]);
        v
    }

    #[test]
    fn reads_wsjtx() {
        assert_eq!(parse(&status("FT8", "W1AW")), Some(Report::Status { mode: "FT8".into(), dx_call: "W1AW".into() }));
        // No call: an empty text, or none at all
        let mut v = head(1);
        v.extend(14_074_000u64.to_be_bytes());
        text(&mut v, "FT8");
        v.extend(u32::MAX.to_be_bytes());
        assert_eq!(parse(&v), Some(Report::Status { mode: "FT8".into(), dx_call: String::new() }));
        let mut v = head(12);
        text(
            &mut v,
            "\n<adif_ver:5>3.1.0\n<programid:6>WSJT-X\n<EOH>\n<call:4>W1AW <gridsquare:4>FN31 <mode:3>FT8 <band:3>20m <EOR>",
        );
        let want = "<call:4>W1AW <gridsquare:4>FN31 <mode:3>FT8 <band:3>20m <EOR>";
        assert_eq!(parse(&v), Some(Report::Logged { adif: want.into() }));
        assert_eq!(parse(&head(0)), Some(Report::Other));
        // Cut short, or something else: no panic
        let s = status("FT8", "W1AW");
        for n in 0..s.len() {
            let _ = parse(&s[..n]);
        }
        assert!(parse(b"<call:4>W1AW").is_none() && parse(&s[..40]).is_none());
        let mut bad = head(1);
        bad.extend([0; 8]);
        bad.extend(0xFFFF_FFF0u32.to_be_bytes());
        assert!(parse(&bad).is_none());
    }
}
