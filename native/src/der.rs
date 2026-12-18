//! Just enough DER to find a certificate's SubjectPublicKeyInfo (what the phone pins).

/// (tag, header length, content length) of the element at the start of `b`.
fn element(b: &[u8]) -> Option<(u8, usize, usize)> {
    let tag = *b.first()?;
    let first = *b.get(1)? as usize;
    let (len, head) = if first < 0x80 {
        (first, 2)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (len, 2 + n)
    };
    (head + len <= b.len()).then_some((tag, head, len))
}

fn children(b: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = vec![];
    let mut rest = b;
    while !rest.is_empty() {
        let (_, head, len) = element(rest)?;
        out.push(&rest[..head + len]);
        rest = &rest[head + len..];
    }
    Some(out)
}

fn content(b: &[u8]) -> Option<&[u8]> {
    let (_, head, len) = element(b)?;
    Some(&b[head..head + len])
}

/// The DER bytes of the certificate's subjectPublicKeyInfo.
pub fn spki(cert: &[u8]) -> Option<&[u8]> {
    let tbs = *children(content(cert)?)?.first()?;
    let fields = children(content(tbs)?)?;
    // [0] version is optional; then serial, signature, issuer, validity, subject, subjectPublicKeyInfo
    let skip = usize::from(fields.first()?.first() == Some(&0xa0));
    fields.get(skip + 5).copied().filter(|f| f.first() == Some(&0x30))
}
