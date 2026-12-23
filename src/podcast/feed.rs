//! RSS 2.0 rendering, with the itunes extension podcast apps expect.

use std::collections::BTreeMap;

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use rss::extension::itunes::{ITunesChannelExtension, ITunesItemExtension};
use rss::{Channel, Enclosure, Guid, Image, Item};

use super::store::Episode;

/// Everything outside RFC 3986 "unreserved". File names contain brackets and
/// Cyrillic, which some podcast apps refuse to see unescaped in a URL.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');

pub fn feed_url(base_url: &str, secret: &str) -> String {
    format!("{base_url}/{secret}/feed.xml")
}

fn media_url(base_url: &str, secret: &str, file: &str) -> String {
    format!("{base_url}/{secret}/media/{}", utf8_percent_encode(file, PATH_SEGMENT))
}

/// `h:mm:ss`
pub fn hms(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Drop characters XML 1.0 cannot represent even when escaped. Descriptions do
/// contain them now and then, and one is enough to break the whole feed.
fn xml_safe(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\0'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\u{fffe}' | '\u{ffff}'))
        .collect()
}

/// `episodes` must be newest first.
pub fn render(folder: &str, base_url: &str, secret: &str, episodes: &[Episode]) -> String {
    let title = xml_safe(&format!("{folder} Inbox"));
    let media = |file: &str| media_url(base_url, secret, file);
    let cover = episodes.iter().find_map(|e| e.cover_file.as_deref()).map(media);

    let items = episodes
        .iter()
        .map(|e| Item {
            title: Some(xml_safe(&e.title)),
            link: Some(xml_safe(&e.url)),
            description: Some(xml_safe(&e.description)),
            guid: Some(Guid { value: xml_safe(&e.guid()), permalink: false }),
            pub_date: Some(e.added_at.to_rfc2822()),
            enclosure: Some(Enclosure {
                url: media(&e.audio_file),
                length: e.size.to_string(),
                mime_type: "audio/mp4".into(),
            }),
            itunes_ext: Some(ITunesItemExtension {
                author: Some(xml_safe(&e.author)),
                duration: Some(hms(e.duration_secs)),
                image: e.cover_file.as_deref().map(media),
                explicit: Some("false".into()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect();

    Channel {
        title: title.clone(),
        link: base_url.to_string(),
        description: "Приватни подкаст фид".into(),
        image: cover.clone().map(|url| Image {
            url,
            title: title.clone(),
            link: base_url.to_string(),
            ..Default::default()
        }),
        itunes_ext: Some(ITunesChannelExtension {
            author: Some(title),
            block: Some("yes".into()),
            explicit: Some("false".into()),
            image: cover,
            ..Default::default()
        }),
        namespaces: BTreeMap::from([(
            "itunes".to_string(),
            "http://www.itunes.com/dtds/podcast-1.0.dtd".to_string(),
        )]),
        items,
        ..Default::default()
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::super::store::tests::episode;
    use super::*;

    const BASE: &str = "https://h.ts.net";

    #[test]
    fn awkward_text_survives_a_round_trip() {
        let mut e = episode("a", 0);
        e.title = "Tom & Jerry <b>\"live\"</b> ]]> 'да'".into();
        e.author = "A & B <c>".into();
        e.description = "<p>1 < 2 && ]]> </description>\x0b\x00\nдруги ред 🎙".into();
        e.url = "https://example.com/?a=1&b=2".into();
        let xml = render("Коља & Co", BASE, "s3cret", std::slice::from_ref(&e));

        let channel = Channel::read_from(xml.as_bytes()).expect("the feed must be valid XML");
        assert_eq!(channel.title(), "Коља & Co Inbox");
        let item = &channel.items()[0];
        assert_eq!(item.title(), Some(e.title.as_str()));
        assert_eq!(item.link(), Some(e.url.as_str()));
        assert_eq!(item.itunes_ext().unwrap().author(), Some("A & B <c>"));
        assert_eq!(item.description(), Some("<p>1 < 2 && ]]> </description>\nдруги ред 🎙"));
    }

    #[test]
    fn items_keep_their_order_and_carry_complete_enclosures() {
        let xml = render("Kolja", BASE, "s3cret", &[episode("new", 1), episode("old", 0)]);
        let channel = Channel::read_from(xml.as_bytes()).unwrap();
        let guids: Vec<_> = channel.items().iter().map(|i| i.guid().unwrap()).collect();
        assert_eq!(guids[0].value(), "youtube:new");
        assert_eq!(guids[1].value(), "youtube:old");
        assert!(!guids[0].is_permalink());

        let item = &channel.items()[0];
        let enclosure = item.enclosure().unwrap();
        assert_eq!(
            enclosure.url(),
            "https://h.ts.net/s3cret/media/\
             %D0%95%D0%BF%D0%B8%D0%B7%D0%BE%D0%B4%D0%B0%20%26%20%5Bnew%5D.m4a"
        );
        assert_eq!(enclosure.length(), "5");
        assert_eq!(enclosure.mime_type(), "audio/mp4");
        assert_eq!(item.pub_date(), Some("Fri, 2 Jan 2026 12:00:00 +0000"));
        let itunes = item.itunes_ext().unwrap();
        assert_eq!(itunes.duration(), Some("1:02:05"));
        assert!(itunes.image().unwrap().ends_with("%5Bnew%5D.jpg"));

        let itunes = channel.itunes_ext().unwrap();
        assert_eq!(itunes.block(), Some("yes"));
        assert_eq!(itunes.explicit(), Some("false"));
        assert!(itunes.image().unwrap().ends_with("%5Bnew%5D.jpg"));
        assert!(channel.image().unwrap().url().ends_with("%5Bnew%5D.jpg"));
    }

    #[test]
    fn an_empty_feed_is_valid() {
        let xml = render("Kolja", BASE, "s3cret", &[]);
        let channel = Channel::read_from(xml.as_bytes()).unwrap();
        assert_eq!(channel.title(), "Kolja Inbox");
        assert!(channel.items().is_empty() && channel.image().is_none());
    }
}
