//! The canvas font families, bundled so server-side rendering and text
//! measurement work without system fonts. Each family stands in for the
//! first face of the editor's `FONT_STACK` (`renderers/style.ts`); Gelasio is
//! metric-compatible with Georgia. All are SIL Open Font License fonts (see
//! `assets/fonts/OFL-*.txt`).

use std::sync::{Arc, LazyLock};

use resvg::usvg::fontdb;
use ttf_parser::{Face, Tag};

struct Family {
    key: &'static str,
    /// The family name inside the font file, used in rendered SVG.
    name: &'static str,
    data: &'static [u8],
}

const FAMILIES: &[Family] = &[
    Family {
        key: "sans",
        name: "Geist",
        data: include_bytes!("../../../assets/fonts/Geist.ttf"),
    },
    Family {
        key: "serif",
        name: "Gelasio",
        data: include_bytes!("../../../assets/fonts/Gelasio.ttf"),
    },
    Family {
        key: "mono",
        name: "Geist Mono",
        data: include_bytes!("../../../assets/fonts/GeistMono.ttf"),
    },
    Family {
        key: "sketch",
        name: "Shantell Sans",
        data: include_bytes!("../../../assets/fonts/ShantellSans.ttf"),
    },
    Family {
        key: "display",
        name: "Outfit",
        data: include_bytes!("../../../assets/fonts/Outfit.ttf"),
    },
    Family {
        key: "script",
        name: "Dancing Script",
        data: include_bytes!("../../../assets/fonts/DancingScript.ttf"),
    },
    Family {
        key: "heading",
        name: "Lilita One",
        data: include_bytes!("../../../assets/fonts/LilitaOne.ttf"),
    },
];

fn family(key: &str) -> &'static Family {
    FAMILIES
        .iter()
        .find(|family| family.key == key)
        .unwrap_or(&FAMILIES[0])
}

/// The font family name to write in SVG for a canvas `fontFamily` value.
pub(super) fn svg_family(key: &str) -> &'static str {
    family(key).name
}

/// Every bundled face, and nothing from the host, so renders are the same
/// on every machine.
pub(super) static DATABASE: LazyLock<Arc<fontdb::Database>> = LazyLock::new(|| {
    let mut database = fontdb::Database::new();
    for family in FAMILIES {
        database.load_font_data(family.data.to_vec());
    }
    database.set_sans_serif_family(FAMILIES[0].name);
    database.set_serif_family("Gelasio");
    database.set_monospace_family("Geist Mono");
    database.set_cursive_family("Dancing Script");
    Arc::new(database)
});

/// Text in rendered SVG resolves against the bundled faces only.
pub(super) static RESOLVER: LazyLock<resvg::usvg::FontdbResolver> =
    LazyLock::new(|| resvg::usvg::FontdbResolver::new(|| DATABASE.clone()));

/// Where the top of the em box sits above the baseline, as a fraction of the
/// font size: the canvas draws text with `textBaseline = "top"`.
pub(super) fn ascent(family_key: &str) -> f64 {
    let face = Face::parse(family(family_key).data, 0).expect("bundled fonts parse");
    let ascender = f64::from(face.ascender());
    let descender = f64::from(face.descender());
    ascender / (ascender - descender)
}

/// Measures text in one family, weight and size, as `ctx.measureText` does
/// in the editor (glyph advances, no kerning).
pub(super) struct Measure {
    face: Face<'static>,
    scale: f64,
}

impl Measure {
    pub(super) fn new(family_key: &str, bold: bool, font_size: f64) -> Self {
        let family = family(family_key);
        let mut face = Face::parse(family.data, 0).expect("bundled fonts parse");
        // The bundled fonts are variable: pick the weight the canvas draws.
        face.set_variation(Tag::from_bytes(b"wght"), if bold { 700.0 } else { 400.0 });
        let scale = font_size / f64::from(face.units_per_em());
        Self { face, scale }
    }

    pub(super) fn width(&self, text: &str) -> f64 {
        let units: f64 = text
            .chars()
            .map(|c| {
                let glyph = self
                    .face
                    .glyph_index(c)
                    .or_else(|| self.face.glyph_index('?'))
                    .unwrap_or_default();
                f64::from(self.face.glyph_hor_advance(glyph).unwrap_or(0))
            })
            .sum();
        units * self.scale
    }
}

/// Greedy word wrap, the editor's `wrapText`: words are split on runs of
/// whitespace and a word wider than the line stays whole on its own line.
pub(super) fn wrap(
    text: &str,
    max_width: Option<f64>,
    measure: &dyn Fn(&str) -> f64,
) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let Some(max) = max_width.filter(|width| *width > 0.0) else {
            lines.push(paragraph.to_owned());
            continue;
        };
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut line = String::new();
        for token in split_keeping_whitespace(paragraph) {
            let next = format!("{line}{token}");
            if !line.is_empty() && measure(&next) > max {
                lines.push(line.trim_end().to_owned());
                line = token.trim_start().to_owned();
            } else {
                line = next;
            }
        }
        lines.push(line.trim_end().to_owned());
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// `paragraph.split(/(\s+)/)`: words and the whitespace runs between them.
fn split_keeping_whitespace(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut in_space = None;
    for (index, c) in text.char_indices() {
        let space = c.is_whitespace();
        if in_space.is_some_and(|previous| previous != space) {
            tokens.push(&text[start..index]);
            start = index;
        }
        in_space = Some(space);
    }
    if start < text.len() {
        tokens.push(&text[start..]);
    }
    tokens
}

/// Lines and box size of wrapped text, the editor's `measureWrappedText`.
pub(super) struct TextLayout {
    pub lines: Vec<String>,
    pub width: f64,
    pub height: f64,
}

pub(super) const LINE_HEIGHT: f64 = 1.3;

pub(super) fn layout(
    text: &str,
    family_key: &str,
    bold: bool,
    font_size: f64,
    max_width: Option<f64>,
) -> TextLayout {
    let measure = Measure::new(family_key, bold, font_size);
    let lines = wrap(text, max_width, &|line| measure.width(line));
    let width = lines
        .iter()
        .map(|line| measure.width(if line.is_empty() { " " } else { line }))
        .fold(0.0_f64, f64::max)
        .max(12.0);
    let height = (lines.len() as f64 * font_size * LINE_HEIGHT).max(font_size);
    TextLayout {
        lines,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_family_loads_under_its_svg_name() {
        let database = &*DATABASE;
        for family in FAMILIES {
            assert!(
                database
                    .faces()
                    .any(|face| face.families.iter().any(|(name, _)| name == family.name)),
                "{} is not in the font database",
                family.name
            );
        }
    }

    #[test]
    fn bold_and_larger_text_measure_wider() {
        let regular = Measure::new("sans", false, 20.0).width("Regional Kafka");
        let bold = Measure::new("sans", true, 20.0).width("Regional Kafka");
        let large = Measure::new("sans", false, 40.0).width("Regional Kafka");
        assert!(regular > 60.0 && regular < 200.0, "{regular}");
        assert!(bold > regular);
        assert!((large - regular * 2.0).abs() < 0.01);
    }

    #[test]
    fn wrapping_matches_the_editor() {
        let measure = |line: &str| line.chars().count() as f64 * 10.0;
        assert_eq!(
            wrap("one two three", Some(75.0), &measure),
            ["one two", "three"]
        );
        // A word wider than the line keeps a line of its own.
        assert_eq!(
            wrap("a verylongword b", Some(50.0), &measure),
            ["a", "verylongword", "b"]
        );
        assert_eq!(
            wrap("one\n\ntwo", Some(500.0), &measure),
            ["one", "", "two"]
        );
        assert_eq!(wrap("one two", None, &measure), ["one two"]);
    }
}
