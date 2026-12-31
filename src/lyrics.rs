use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use actix_web::{HttpRequest, Responder, Result, get, web};
use askama::Template;
use futures::future;
use log::warn;
use scraper::node::Element;
use scraper::{ElementRef, Html, Node, Selector};
use serde::Deserialize;

use crate::genius::{self, GeniusReferent, GeniusSong};
use crate::settings::{Settings, settings_from_req};
use crate::templates::template;
use crate::utils;

static SONG_ID_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("meta[property='twitter:app:url:iphone']").unwrap());
static LYRIC_SELECTOR: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("div[data-lyrics-container=true]").unwrap());

#[derive(Default)]
struct Verse {
    title: Option<TextLyric>,
    lyrics: Vec<Lyric>,
}

enum Lyric {
    Text(TextLyric),
    Blank,
}

struct TextLyric {
    parts: Vec<LyricPart>,
}

struct LyricPart {
    text: String,
    referent: Option<Referent>,
}

#[derive(Clone, Copy)]
struct Referent {
    id: u32,
    // Repeated sections share a referent, so the id alone can't anchor the clicked line.
    occurrence: usize,
    // Only the first part of each occurrence carries the anchor.
    anchor: bool,
}

impl Referent {
    // The first occurrence keeps Genius's own `note-{id}`, so their links open it.
    fn note_id(&self) -> String {
        match self.occurrence {
            1 => format!("note-{}", self.id),
            n => format!("note-{}-{n}", self.id),
        }
    }
}

struct Annotation {
    pub quote: String,
    pub body: String,
    pub votes: i32,
}

impl Annotation {
    fn from_referent(referent: GeniusReferent) -> Option<(u32, Self)> {
        let annotation = referent.annotations.into_iter().next()?;
        Some((
            referent.id,
            Annotation {
                quote: referent.fragment,
                body: annotation.body.html,
                votes: annotation.votes_total,
            },
        ))
    }
}

#[derive(Template)]
#[template(path = "lyrics.html")]
struct LyricsTemplate<'a> {
    settings: Settings,
    verses: Vec<Verse>,
    // Keyed by referent id. Empty unless the page was opened through an annotation link.
    annotations: HashMap<u32, Annotation>,
    path: &'a str,
    song: GeniusSong,
}

#[derive(Debug, Deserialize)]
pub struct LyricsQuery {
    id: Option<u32>,
    // Same format Genius redirects annotation links to (`?referent_id={id}#note-{id}`).
    // Its presence is what loads annotations; the fragment picks the one to show.
    referent_id: Option<u32>,
}

// Non-song texts (speeches, poems, etc.) end in '-annotated' instead of '-lyrics'.
#[get("/{path:[^/]+-(?:lyrics|annotated)}")]
pub async fn lyrics(req: HttpRequest, info: web::Query<LyricsQuery>) -> Result<impl Responder> {
    let document: Html;
    let song: GeniusSong;
    let annotations: HashMap<u32, Annotation>;

    let path = req.match_info().query("path").trim_end_matches('?');

    if let Some(id) = info.id {
        let responses = future::join3(
            genius::get_text(genius::SubDomain::Root, path, None),
            genius::get_song(id),
            get_annotations(id, info.referent_id),
        )
        .await;
        document = Html::parse_document(&responses.0?);
        song = responses.1?;
        annotations = responses.2;
    } else {
        let lyric_page = genius::get_text(genius::SubDomain::Root, path, None).await?;
        document = Html::parse_document(&lyric_page);
        let id = get_song_id(&document)?;
        let responses =
            future::join(genius::get_song(id), get_annotations(id, info.referent_id)).await;
        song = responses.0?;
        annotations = responses.1;
    }

    let verses = parse_lyrics(&document);

    Ok(template(LyricsTemplate {
        settings: settings_from_req(&req),
        verses,
        annotations,
        path,
        song,
    }))
}

fn get_song_id(document: &Html) -> crate::Result<u32> {
    Ok(document
        .select(&SONG_ID_SELECTOR)
        .next()
        .ok_or("Failed to find meta tag with song ID")?
        .value()
        .attr("content")
        .and_then(|content| content.strip_prefix("genius://songs/"))
        .ok_or("Failed to find content attribute")?
        .parse::<u32>()?)
}

// Genius caps referent pages at 50.
const REFERENTS_PER_PAGE: u8 = 50;
const MAX_REFERENT_PAGES: u8 = 5;

// Failed annotations shouldn't take the lyrics down with them.
async fn get_annotations(song_id: u32, referent_id: Option<u32>) -> HashMap<u32, Annotation> {
    let mut annotations = HashMap::new();
    let Some(referent_id) = referent_id else {
        return annotations;
    };

    for page in 1..=MAX_REFERENT_PAGES {
        let referents = match genius::get_song_referents(song_id, page, REFERENTS_PER_PAGE).await {
            Ok(referents) => referents,
            Err(err) => {
                warn!("Failed to fetch annotations for song {song_id} (page {page}): {err}");
                break;
            }
        };
        let count = referents.len();
        annotations.extend(referents.into_iter().filter_map(Annotation::from_referent));
        // The response's `next_page` is always null, so a short page is the only end marker.
        if count < REFERENTS_PER_PAGE as usize {
            break;
        }
    }

    // The list omits verified annotations, so the clicked one may still be missing.
    if !annotations.contains_key(&referent_id) {
        match genius::get_referent(referent_id).await {
            Ok(referent) => annotations.extend(Annotation::from_referent(referent)),
            Err(err) => warn!("Failed to fetch annotation for referent {referent_id}: {err}"),
        }
    }

    annotations
}

/// Turns the lyrics containers of a Genius song page into verses.
///
/// Genius splits the lyrics over several `data-lyrics-container` divs with ads and sidebars in between
/// them. Inside a container, lines are separated by `<br>`, paragraphs by two of them, and section
/// headings are lines wrapped in square brackets. Any of those may be split over inline elements
/// (`<i>`, `<b>`, annotation links), so lines are always judged by their combined text.
fn parse_lyrics(document: &Html) -> Vec<Verse> {
    let mut builder = LyricsBuilder::default();
    for container in document.select(&LYRIC_SELECTOR) {
        builder.block_break();
        collect_lyrics(container, None, &mut builder);
    }

    let mut verses = builder.finish();
    if verses.is_empty() {
        verses.push(Verse {
            title: None,
            lyrics: vec![Lyric::Text(TextLyric {
                parts: vec![LyricPart {
                    text: "This song has no lyrics.".to_owned(),
                    referent: None,
                }],
            })],
        });
    }
    verses
}

fn collect_lyrics(element: ElementRef, referent: Option<Referent>, builder: &mut LyricsBuilder) {
    for child in element.children() {
        match child.value() {
            Node::Text(text) => builder.text(text, referent),
            Node::Element(e) if e.name() == "br" => builder.line_break(),
            // The song summary and contributor information sit inside the first container in this div.
            Node::Element(e) if e.attr("data-exclude-from-selection").is_some() => {
                builder.block_break();
            }
            Node::Element(e) => {
                let child_referent = get_referent(e, builder).or(referent);
                if let Some(child) = ElementRef::wrap(child) {
                    collect_lyrics(child, child_referent, builder);
                }
            }
            _ => {}
        }
    }
}

/// Annotated lyrics are wrapped in a link to the referent, e.g. `/12345/Artist-song/Fragment`.
fn get_referent(element: &Element, builder: &mut LyricsBuilder) -> Option<Referent> {
    if element.name() != "a" {
        return None;
    }
    let path = element.attr("href")?.trim_start_matches('/');
    let id = path.split_once('/')?.0.parse::<u32>().ok()?;
    Some(builder.next_referent(id))
}

#[derive(Default)]
struct LyricsBuilder {
    verses: Vec<Verse>,
    verse: Verse,
    /// The parts of the line currently being read.
    line: Vec<LyricPart>,
    occurrences: HashMap<u32, usize>,
    anchored: HashSet<(u32, usize)>,
}

impl LyricsBuilder {
    fn next_referent(&mut self, id: u32) -> Referent {
        let occurrence = self.occurrences.entry(id).or_default();
        *occurrence += 1;
        Referent {
            id,
            occurrence: *occurrence,
            anchor: true,
        }
    }

    fn text(&mut self, text: &str, mut referent: Option<Referent>) {
        if text.is_empty() {
            return;
        }
        if let Some(current) = referent.as_mut() {
            current.anchor = self.anchored.insert((current.id, current.occurrence));
        }
        // Text split over inline elements, like `<i>M</i><i>ike</i>`, belongs to the same part so
        // the template won't put whitespace between the pieces.
        match self.line.last_mut() {
            Some(last)
                if last.referent.map(|r| (r.id, r.occurrence))
                    == referent.map(|r| (r.id, r.occurrence)) =>
            {
                last.text.push_str(text);
            }
            _ => self.line.push(LyricPart {
                text: text.to_owned(),
                referent,
            }),
        }
    }

    fn line_break(&mut self) {
        let parts = std::mem::take(&mut self.line);
        let text = parts
            .iter()
            .map(|part| part.text.as_str())
            .collect::<String>();
        let text = text.trim();
        if text.is_empty() {
            self.paragraph_break();
        } else if text.starts_with('[') && text.ends_with(']') {
            self.finish_verse();
            self.verse.title = Some(TextLyric { parts });
        } else {
            self.verse.lyrics.push(Lyric::Text(TextLyric { parts }));
        }
    }

    /// Something that isn't lyrics (another container, an ad, the song summary) ended or started
    /// here, which cuts the current line short and separates paragraphs on either side of it.
    fn block_break(&mut self) {
        self.line_break();
        self.paragraph_break();
    }

    fn paragraph_break(&mut self) {
        if matches!(self.verse.lyrics.last(), Some(Lyric::Text(_))) {
            self.verse.lyrics.push(Lyric::Blank);
        }
    }

    fn finish_verse(&mut self) {
        let mut verse = std::mem::take(&mut self.verse);
        while matches!(verse.lyrics.last(), Some(Lyric::Blank)) {
            verse.lyrics.pop();
        }
        if verse.title.is_some() || !verse.lyrics.is_empty() {
            self.verses.push(verse);
        }
    }

    fn finish(mut self) -> Vec<Verse> {
        self.line_break();
        self.finish_verse();
        self.verses
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lyrics part of a Genius song page, laid out the way Genius sends it.
    const GENIUS_PAGE: &str = concat!(
        "<html><body>",
        "<div data-lyrics-container=\"true\" class=\"Lyrics__Container-sc-12f9e8d3-1 jhVhlB\">",
        "<div data-exclude-from-selection=\"true\"><button><span>3 Contributors</span></button>",
        "<h2 font-weight=\"light\">Lorem Ipsum Lyrics</h2></div>",
        "[Verse 1: <b>Lorem</b>, <i>Ipsum &amp; Dolor</i>]<br/>",
        "Lorem ipsum <i>dolor</i> sit amet<br/>",
        "<a href=\"/111/Lorem-ipsum/Consectetur-adipiscing-elit\" data-ignore-on-click-outside=\"true\">",
        "<span>Consectetur adipiscing elit</span></a>",
        "<span tabindex=\"0\"></span><span><span tabindex=\"0\"></span></span><br/>",
        "<a href=\"/222/Lorem-ipsum/Sed-do-eiusmod\" data-ignore-on-click-outside=\"true\">",
        "<span>Sed do eiusmod</span></a>",
        "<span tabindex=\"0\"></span><span><span tabindex=\"0\"></span></span> tempor incididunt<br/>",
        "<b>Ut labore et </b><b>dolore</b><br/><br/>",
        "Magna aliqua ut enim<br/>",
        "<a href=\"/333/Lorem-ipsum/Ad-minim-veniam-quis-nostrud\" data-ignore-on-click-outside=\"true\">",
        "<span>Ad minim <i>veniam</i><br/>Quis nostrud</span></a>",
        "<span tabindex=\"0\"></span><span><span tabindex=\"0\"></span></span><br/>",
        "</div>",
        "<div class=\"RightSidebar__Container-sc-eb801a17-0\">",
        "<div id=\"div-gpt-ad-desktop_song_lyrics_sidebar-desktop_song_lyrics_sidebar-1\"></div>",
        "<aside><div>You might also like</div></aside></div>",
        "<div data-lyrics-container=\"true\" class=\"Lyrics__Container-sc-12f9e8d3-1 jhVhlB\"></div>",
        "<div data-exclude-from-selection=\"true\">",
        "<div id=\"div-gpt-ad-desktop_song_lyrics_inread-desktop_song_lyrics_inread-1\"></div></div>",
        "<div data-lyrics-container=\"true\" class=\"Lyrics__Container-sc-12f9e8d3-1 jhVhlB\">",
        "Exercitation ullamco<br/>Laboris nisi ut<br/><br/>",
        "<a href=\"/444/Lorem-ipsum/Chorus-lorem\" data-ignore-on-click-outside=\"true\">",
        "<span>[Chorus: Lorem]</span></a>",
        "<span tabindex=\"0\"></span><span><span tabindex=\"0\"></span></span><br/>",
        "Duis aute irure<br/>",
        "<i>Dolor in reprehenderit</i>",
        "</div>",
        "</body></html>",
    );

    // Genius serves the lyrics container minified, without whitespace between elements.
    const LYRICS: &str = concat!(
        r#"<div data-lyrics-container="true">"#,
        r#"<div data-exclude-from-selection="true"><a href="/artists/Some-artist">Artist</a> summary</div>"#,
        "[Intro]<br>",
        r#"<a href="/101/Some-song/First-line"><span>First line<br>of the referent</span></a><span tabindex="0"></span><br>"#,
        "Plain line<br><br>",
        "[Chorus]<br>",
        r#"Plain start, <a href="/202/Some-song/Annotated-end">annotated end</a><span tabindex="0"></span><br>"#,
        r#"<a href="/202/Some-song/Annotated-end">Repeated</a><span tabindex="0"></span>"#,
        "</div>"
    );

    fn parse(html: &str) -> Vec<Verse> {
        parse_lyrics(&Html::parse_document(html))
    }

    fn container(body: &str) -> String {
        format!("<html><body><div data-lyrics-container=\"true\">{body}</div></body></html>")
    }

    /// Renders verses as text: the title on its own line, then one line per lyric, where each
    /// part is wrapped in `|` and suffixed with `@id` when annotated, and blank lines are empty.
    fn render(verses: &[Verse]) -> String {
        let mut out = String::new();
        for verse in verses {
            if let Some(title) = &verse.title {
                for part in &title.parts {
                    if let Some(referent) = part.referent {
                        out.push('|');
                        out.push_str(&part.text);
                        out.push_str(&format!("@{}", referent.id));
                        out.push('|');
                    } else {
                        out.push_str(&part.text);
                    }
                }
            }
            out.push('\n');
            for lyric in &verse.lyrics {
                if let Lyric::Text(text) = lyric {
                    for part in &text.parts {
                        out.push('|');
                        out.push_str(&part.text);
                        if let Some(referent) = part.referent {
                            out.push_str(&format!("@{}", referent.id));
                        }
                        out.push('|');
                    }
                }
                out.push('\n');
            }
        }
        out
    }

    fn parts(verse: &Verse, line: usize) -> &[LyricPart] {
        match &verse.lyrics[line] {
            Lyric::Text(text) => &text.parts,
            Lyric::Blank => panic!("line {line} is blank"),
        }
    }

    fn referent(part: &LyricPart) -> Option<(u32, usize, bool)> {
        part.referent
            .map(|referent| (referent.id, referent.occurrence, referent.anchor))
    }

    #[test]
    fn text_split_over_inline_elements() {
        let verses = parse(&container(
            "[Ch<i>or</i>us: <b>S</b><b>omeone</b>]<br><i>F</i><i>irst</i> line<br>Se<b>cond</b> <i>line</i>",
        ));
        assert_eq!(
            render(&verses),
            "[Chorus: Someone]\n|First line|\n|Second line|\n"
        );
    }

    #[test]
    fn annotations() {
        let verses = parse(&container(concat!(
            "[Verse 1]<br>",
            "<a href=\"/123/Artist-song/First-line\"><span>First line</span></a><span tabindex=\"0\"></span><br>",
            "Second <a href=\"/456/Artist-song/Line\"><span>li</span></a><span tabindex=\"0\"></span>ne<br>",
            "<a href=\"/789/Artist-song/Third-line-fourth-line\"><span>Third line<br>Fourth line</span></a>",
            "<span tabindex=\"0\"></span><br>",
            "<a href=\"https://example.com/not-an-annotation\">Fifth line</a><br>",
        )));
        assert_eq!(
            render(&verses),
            "[Verse 1]\n|First line@123|\n|Second ||li@456||ne|\n|Third line@789|\n|Fourth line@789|\n|Fifth line|\n"
        );
    }

    #[test]
    fn annotated_header() {
        let verses = parse(&container(concat!(
            "<a href=\"/123/Artist-song/Bridge\"><span>[Bridge: Artist]</span></a><br>",
            "Line",
        )));
        let title = verses[0].title.as_ref().unwrap();
        assert_eq!(title.parts.len(), 1);
        assert_eq!(title.parts[0].text, "[Bridge: Artist]");
        assert_eq!(referent(&title.parts[0]), Some((123, 1, true)));
    }

    #[test]
    fn parse_lyrics_keeps_referent_ids_without_fetching() {
        let document = Html::parse_document(LYRICS);
        let verses = parse_lyrics(&document);
        let verse = |expected| {
            verses
                .iter()
                .find(|v| {
                    v.title.as_ref().is_some_and(|title| {
                        title
                            .parts
                            .iter()
                            .map(|part| part.text.as_str())
                            .collect::<String>()
                            == expected
                    })
                })
                .unwrap()
        };

        let intro = verse("[Intro]");
        assert_eq!(intro.lyrics.len(), 3);
        assert_eq!(parts(intro, 0)[0].text, "First line");
        assert_eq!(referent(&parts(intro, 0)[0]), Some((101, 1, true)));
        assert_eq!(parts(intro, 1)[0].text, "of the referent");
        assert_eq!(referent(&parts(intro, 1)[0]), Some((101, 1, false)));
        assert_eq!(referent(&parts(intro, 2)[0]), None);

        let line = parts(verse("[Chorus]"), 0);
        assert_eq!(referent(&line[0]), None);
        assert_eq!(line[1].text, "annotated end");
        assert_eq!(referent(&line[1]), Some((202, 1, true)));

        // A repeated section links to the same referent again; it needs its own anchor.
        let repeated = &parts(verse("[Chorus]"), 1)[0];
        assert_eq!(referent(repeated), Some((202, 2, true)));
        assert_eq!(line[1].referent.unwrap().note_id(), "note-202");
        assert_eq!(repeated.referent.unwrap().note_id(), "note-202-2");
    }

    fn test_song() -> GeniusSong {
        serde_json::from_str(
            r#"{
                "id": 1, "title": "Song", "path": "/Artist-song-lyrics",
                "header_image_url": "https://example.com/header.png",
                "release_date_for_display": null,
                "song_art_image_thumbnail_url": "https://example.com/thumb.png",
                "album": null, "stats": { "pageviews": null },
                "primary_artist": {
                    "id": 1, "name": "Artist", "alternate_names": null,
                    "image_url": "https://example.com/artist.png",
                    "url": "https://genius.com/artists/Artist",
                    "description": null, "popular_songs": null, "facebook_name": null
                }
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn template_puts_no_whitespace_between_parts() {
        let song = test_song();
        let verses = parse(&container(concat!(
            "<a href=\"/456/Artist-song/Bridge\"><span>[Bridge]</span></a><br>",
            "[Verse 1]<br><i>F</i><i>irst</i> <a href=\"/123/Artist-song/Li\"><span>li</span></a>ne",
        )));
        let page = LyricsTemplate {
            settings: Settings::default(),
            verses,
            annotations: HashMap::new(),
            path: "Artist-song-lyrics",
            song,
        }
        .render()
        .unwrap();
        assert!(
            page.contains("<h2 class=\"song-lyric\">[Verse 1]</h2>"),
            "{page}"
        );
        assert!(
            page.contains(concat!(
                "<div class=\"song-lyric\">First ",
                "<a class=\"annotation-link\" id=\"ref-123-1\" href=\"/Artist-song-lyrics?id=1&amp;referent_id=123#ref-123-1\">li</a>ne</div>"
            )),
            "{page}"
        );
        assert!(
            page.contains(concat!(
                "<h2 class=\"song-lyric\"><a class=\"annotation-link\" ",
                "href=\"/Artist-song-lyrics?id=1&amp;referent_id=456#ref-456-1\">[Bridge]</a></h2>"
            )),
            "{page}"
        );
    }

    #[test]
    fn annotated_header_template() {
        let html =
            container("<a href=\"/456/Artist-song/Bridge\"><span>[Bridge]</span></a><br>Line");
        let mut annotations = HashMap::new();
        annotations.insert(
            456,
            Annotation {
                quote: "[Bridge]".to_owned(),
                body: "Bridge annotation".to_owned(),
                votes: 1,
            },
        );
        let page = LyricsTemplate {
            settings: Settings::default(),
            verses: parse(&html),
            annotations,
            path: "Artist-song-lyrics",
            song: test_song(),
        }
        .render()
        .unwrap();

        assert!(page.contains("<a class=\"annotation-link\" href=\"#note-456\">[Bridge]</a>"));
        assert!(page.contains("class=\"annotation-anchor\" id=\"ref-456-1\""));
        let header_end = page.find("</h2>").unwrap();
        let anchor = page.find("class=\"annotation-anchor\"").unwrap();
        let annotation = page.find("id=\"note-456\"").unwrap();
        assert!(header_end < anchor && anchor < annotation, "{page}");
    }

    #[test]
    fn genius_page() {
        // The sidebar and ad between the containers split the first verse into two paragraphs,
        // and the annotated heading still starts a new verse.
        assert_eq!(
            render(&parse(GENIUS_PAGE)),
            concat!(
                "[Verse 1: Lorem, Ipsum & Dolor]\n",
                "|Lorem ipsum dolor sit amet|\n",
                "|Consectetur adipiscing elit@111|\n",
                "|Sed do eiusmod@222|| tempor incididunt|\n",
                "|Ut labore et dolore|\n",
                "\n",
                "|Magna aliqua ut enim|\n",
                "|Ad minim veniam@333|\n",
                "|Quis nostrud@333|\n",
                "\n",
                "|Exercitation ullamco|\n",
                "|Laboris nisi ut|\n",
                "|[Chorus: Lorem]@444|\n",
                "|Duis aute irure|\n",
                "|Dolor in reprehenderit|\n",
            )
        );
    }
}
