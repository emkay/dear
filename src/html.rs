//! Reading the HTML in feeds: text in blocks and runs (for weighting
//! keywords), plain text (for search and rules), and entity decoding.
//!
//! Feed HTML is untrusted and often sloppy, so this is a forgiving scanner,
//! not a parser: `>` inside quoted attributes, comments, CDATA, scripts and
//! styles (closed, unclosed or self-closing), unclosed inline tags and
//! unknown entities are all handled without panics or runaway state.

/// A piece of text within a block, and whether it is emphasised (a
/// heading, bold, italic or link text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub strong: bool,
}

/// Elements whose content isn't text to read.
const SKIPPED: &[&str] = &["noscript", "script", "style", "svg", "template"];

/// Elements that start a new block: text doesn't flow across them.
const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

/// Inline elements whose text is emphasised.
const STRONG: &[&str] = &["a", "b", "em", "i", "strong"];

/// The text of `html` as blocks of runs. Blocks without text are left out.
/// Emphasis is reset at every block, so an unclosed `<b>` only lasts to the
/// end of its paragraph; headings are emphasised throughout.
pub fn blocks(html: &str) -> Vec<Vec<Run>> {
    let lower = html.to_ascii_lowercase();
    let mut out: Vec<Vec<Run>> = Vec::new();
    let mut block: Vec<Run> = Vec::new();
    let mut text = String::new();
    let mut strong = 0usize;
    let flush = |text: &mut String, strong: usize, block: &mut Vec<Run>| {
        if !text.is_empty() {
            let decoded = decode_entities(text);
            if !decoded.trim().is_empty() {
                block.push(Run {
                    text: decoded,
                    strong: strong > 0,
                });
            }
            text.clear();
        }
    };
    let mut i = 0;
    while let Some(lt) = lower[i..].find('<').map(|p| i + p) {
        text.push_str(&html[i..lt]);
        let rest = &lower[lt..];
        if rest.starts_with("<!--") {
            i = rest.find("-->").map_or(html.len(), |p| lt + p + 3);
            text.push(' ');
            continue;
        }
        if rest.starts_with("<![cdata[") {
            let end = rest.find("]]>").map_or(html.len(), |p| lt + p);
            text.push_str(&html[(lt + 9).min(end)..end]);
            i = (end + 3).min(html.len());
            continue;
        }
        let Some(gt) = tag_end(&lower, lt + 1) else {
            break; // an unclosed tag: the rest is markup
        };
        i = gt + 1;
        let tag = &lower[lt + 1..gt];
        let closing = tag.starts_with('/');
        let self_closing = tag.trim_end().ends_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        let name = name.as_str();
        if SKIPPED.contains(&name) {
            text.push(' ');
            if !closing && !self_closing {
                // Skip to the matching close tag, or the end.
                i = lower[i..]
                    .find(&format!("</{name}"))
                    .and_then(|p| tag_end(&lower, i + p + 1))
                    .map_or(html.len(), |end| end + 1);
            }
            continue;
        }
        if BLOCKS.binary_search(&name).is_ok() {
            flush(&mut text, strong, &mut block);
            if !block.is_empty() {
                out.push(std::mem::take(&mut block));
            }
            strong = usize::from(!closing && name.len() == 2 && name.starts_with('h'));
        } else if STRONG.contains(&name) {
            flush(&mut text, strong, &mut block);
            if closing {
                strong = strong.saturating_sub(1);
            } else if !self_closing {
                strong += 1;
            }
        } else {
            // Any other tag still separates words ("a<img>b").
            text.push(' ');
        }
    }
    if i < html.len() && !html[i..].contains('<') {
        text.push_str(&html[i..]);
    }
    flush(&mut text, strong, &mut block);
    if !block.is_empty() {
        out.push(block);
    }
    out
}

/// Where the tag starting after `<` at `from` ends: the first `>` outside
/// quoted attribute values.
fn tag_end(lower: &str, from: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &b) in lower.as_bytes()[from..].iter().enumerate() {
        match (quote, b) {
            (None, b'"' | b'\'') => quote = Some(b),
            (Some(q), _) if b == q => quote = None,
            (None, b'>') => return Some(from + i),
            _ => {}
        }
    }
    None
}

/// The text of `html` on one line, whitespace squeezed: for search, rules
/// and matching tag names.
pub fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    for run in blocks(html).iter().flatten() {
        for word in run.text.split_whitespace() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out
}

/// Decode character references: decimal and hex (`&#39;`, `&#x27;`) and the
/// named ones feeds use (Latin-1 letters and symbols, typographic quotes and
/// dashes). Unknown or malformed ones are left as they are.
pub fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..]
            .find(';')
            .filter(|&end| end <= 32)
            .and_then(|end| Some((entity(&rest[1..=end])?, end + 2)));
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character an entity name (between `&` and `;`) stands for.
fn entity(name: &str) -> Option<char> {
    if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        // NUL and anything invalid become the replacement character.
        return Some(
            char::from_u32(code)
                .filter(|&c| c != '\0')
                .unwrap_or('\u{fffd}'),
        );
    }
    NAMED
        .binary_search_by(|(n, _)| (*n).cmp(name))
        .ok()
        .map(|i| NAMED[i].1)
}

/// Named entities, sorted by name (case matters: `Eacute` is `É`).
const NAMED: &[(&str, char)] = &[
    ("AElig", 'Æ'),
    ("Aacute", 'Á'),
    ("Acirc", 'Â'),
    ("Agrave", 'À'),
    ("Aring", 'Å'),
    ("Atilde", 'Ã'),
    ("Auml", 'Ä'),
    ("Ccedil", 'Ç'),
    ("ETH", 'Ð'),
    ("Eacute", 'É'),
    ("Ecirc", 'Ê'),
    ("Egrave", 'È'),
    ("Euml", 'Ë'),
    ("Iacute", 'Í'),
    ("Icirc", 'Î'),
    ("Igrave", 'Ì'),
    ("Iuml", 'Ï'),
    ("Ntilde", 'Ñ'),
    ("Oacute", 'Ó'),
    ("Ocirc", 'Ô'),
    ("Ograve", 'Ò'),
    ("Oslash", 'Ø'),
    ("Otilde", 'Õ'),
    ("Ouml", 'Ö'),
    ("THORN", 'Þ'),
    ("Uacute", 'Ú'),
    ("Ucirc", 'Û'),
    ("Ugrave", 'Ù'),
    ("Uuml", 'Ü'),
    ("Yacute", 'Ý'),
    ("aacute", 'á'),
    ("acirc", 'â'),
    ("acute", '´'),
    ("aelig", 'æ'),
    ("agrave", 'à'),
    ("amp", '&'),
    ("apos", '\''),
    ("aring", 'å'),
    ("atilde", 'ã'),
    ("auml", 'ä'),
    ("bdquo", '„'),
    ("brvbar", '¦'),
    ("bull", '•'),
    ("ccedil", 'ç'),
    ("cedil", '¸'),
    ("cent", '¢'),
    ("copy", '©'),
    ("curren", '¤'),
    ("dagger", '†'),
    ("deg", '°'),
    ("divide", '÷'),
    ("eacute", 'é'),
    ("ecirc", 'ê'),
    ("egrave", 'è'),
    ("emsp", '\u{2003}'),
    ("ensp", '\u{2002}'),
    ("eth", 'ð'),
    ("euml", 'ë'),
    ("euro", '€'),
    ("frac12", '½'),
    ("frac14", '¼'),
    ("frac34", '¾'),
    ("gt", '>'),
    ("hellip", '…'),
    ("iacute", 'í'),
    ("icirc", 'î'),
    ("iexcl", '¡'),
    ("igrave", 'ì'),
    ("iquest", '¿'),
    ("iuml", 'ï'),
    ("laquo", '«'),
    ("ldquo", '“'),
    ("lsaquo", '‹'),
    ("lsquo", '‘'),
    ("lt", '<'),
    ("macr", '¯'),
    ("mdash", '—'),
    ("micro", 'µ'),
    ("middot", '·'),
    ("minus", '−'),
    ("nbsp", '\u{a0}'),
    ("ndash", '–'),
    ("not", '¬'),
    ("ntilde", 'ñ'),
    ("oacute", 'ó'),
    ("ocirc", 'ô'),
    ("ograve", 'ò'),
    ("ordf", 'ª'),
    ("ordm", 'º'),
    ("oslash", 'ø'),
    ("otilde", 'õ'),
    ("ouml", 'ö'),
    ("para", '¶'),
    ("permil", '‰'),
    ("plusmn", '±'),
    ("pound", '£'),
    ("prime", '′'),
    ("quot", '"'),
    ("raquo", '»'),
    ("rdquo", '”'),
    ("reg", '®'),
    ("rsaquo", '›'),
    ("rsquo", '’'),
    ("sbquo", '‚'),
    ("sect", '§'),
    ("shy", '\u{ad}'),
    ("sup1", '¹'),
    ("sup2", '²'),
    ("sup3", '³'),
    ("szlig", 'ß'),
    ("thinsp", '\u{2009}'),
    ("thorn", 'þ'),
    ("times", '×'),
    ("trade", '™'),
    ("uacute", 'ú'),
    ("ucirc", 'û'),
    ("ugrave", 'ù'),
    ("uml", '¨'),
    ("uuml", 'ü'),
    ("yacute", 'ý'),
    ("yen", '¥'),
    ("yuml", 'ÿ'),
    ("zwj", '\u{200d}'),
    ("zwnj", '\u{200c}'),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(html: &str) -> Vec<Vec<(String, bool)>> {
        blocks(html)
            .into_iter()
            .map(|b| b.into_iter().map(|r| (r.text, r.strong)).collect())
            .collect()
    }

    fn runs(list: &[&[(&str, bool)]]) -> Vec<Vec<(String, bool)>> {
        list.iter()
            .map(|b| b.iter().map(|(t, s)| (t.to_string(), *s)).collect())
            .collect()
    }

    #[test]
    fn tables_are_sorted() {
        assert!(BLOCKS.windows(2).all(|w| w[0] < w[1]), "keep BLOCKS sorted");
        assert!(
            NAMED.windows(2).all(|w| w[0].0 < w[1].0),
            "keep NAMED sorted"
        );
    }

    #[test]
    fn entities() {
        assert_eq!(
            decode_entities("don&#x27;t &mdash; caf&eacute; &#39;q&#39; &amp;amp; &lt;b&gt;"),
            "don't — café 'q' &amp; <b>"
        );
        assert_eq!(
            decode_entities("AT&T &bogus; &#xZZ; & &#0; &#xD800;"),
            "AT&T &bogus; &#xZZ; & \u{fffd} \u{fffd}"
        );
        assert_eq!(decode_entities("&Eacute;&eacute;"), "Éé");
        assert_eq!(decode_entities("tail &amp"), "tail &amp", "no semicolon");
    }

    #[test]
    fn blocks_runs_and_emphasis() {
        assert_eq!(
            texts("<p>Plain <b>bold</b> and <a href=\"x\">link</a>.</p><h2>Title</h2><p>Next</p>"),
            runs(&[
                &[
                    ("Plain ", false),
                    ("bold", true),
                    (" and ", false),
                    ("link", true),
                    (".", false)
                ],
                &[("Title", true)],
                &[("Next", false)],
            ])
        );
        // An unclosed <b> lasts to the end of its block only.
        assert_eq!(
            texts("<p><b>loud</p><p>quiet</p>"),
            runs(&[&[("loud", true)], &[("quiet", false)]])
        );
        // A stray close tag doesn't go negative.
        assert_eq!(texts("</b></b><p>x</p>"), runs(&[&[("x", false)]]));
    }

    #[test]
    fn skipped_and_awkward_markup() {
        let html = "<p>a<script>evil()</script>b<!-- hidden <p> -->c</p>\
                    <p title=\"x > y\">d<img src=x>e</p>\
                    <script src=x />f<style>p{}</style>g\
                    <p><![CDATA[h & i]]></p><SCRIPT>no</SCRIPT>j";
        assert_eq!(plain_text(html), "a b c d e f g h & i j");
        assert_eq!(plain_text("<p>a</p><script>never closed"), "a");
        assert_eq!(plain_text("text <b"), "text", "an unclosed tag is markup");
        assert_eq!(plain_text("<p>a&nbsp;b</p>\n<p>c</p>"), "a b c");
        assert_eq!(plain_text("é<b>ü</b>ñ — 日本"), "é ü ñ — 日本");
        assert_eq!(plain_text(""), "");
    }
}
