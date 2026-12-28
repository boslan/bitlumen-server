use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

use super::flavour::{extract_infohash, SearchReleaseHit};
use super::hit_meta::extract_magnet_xl;

#[derive(Default)]
struct XmlItem {
    title: String,
    link: String,
    guid: String,
    enclosure_url: String,
    enclosure_len: u64,
    size: u64,
    seeders: u64,
    peers: u64,
    infohash: Option<String>,
    magnet: Option<String>,
    tracker: Option<String>,
    categories: Vec<u32>,
}

struct XmlParseState {
    saw_rss_or_caps: bool,
    in_item: bool,
    current_tag: String,
    current: XmlItem,
    items: Vec<SearchReleaseHit>,
}

#[derive(Clone, Copy)]
struct OpenTag<'a> {
    name: &'a str,
    el: &'a BytesStart<'a>,
    reader: &'a Reader<&'a [u8]>,
    is_empty: bool,
}

impl XmlParseState {
    fn new() -> Self {
        Self {
            saw_rss_or_caps: false,
            in_item: false,
            current_tag: String::new(),
            current: XmlItem::default(),
            items: Vec::new(),
        }
    }

    fn on_tag_open(&mut self, tag: OpenTag<'_>) {
        if tag.name == "rss" || tag.name == "caps" || tag.name == "feed" {
            self.saw_rss_or_caps = true;
        }
        if !tag.is_empty && tag.name == "item" {
            self.in_item = true;
            self.current = XmlItem::default();
            return;
        }
        if self.in_item {
            handle_item_attrs(&mut self.current, tag.name, tag.el, tag.reader);
            if !tag.is_empty {
                self.current_tag = tag.name.to_string();
            }
        }
    }

    fn on_tag_close(&mut self, name: &str) {
        if name == "item" && self.in_item {
            if let Some(hit) = finalize_xml_item(&self.current) {
                self.items.push(hit);
            }
            self.in_item = false;
        }
        self.current_tag.clear();
    }
}

/// Parse Torznab RSS XML or `<caps>` XML; empty `<rss>` / `<caps>` yields `Some(vec![])`.
pub(super) fn parse_torznab_xml(body: &[u8]) -> Option<Vec<SearchReleaseHit>> {
    let text = std::str::from_utf8(body).ok()?.trim();
    if !text.starts_with('<') {
        return None;
    }

    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);

    let mut state = XmlParseState::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let qn = e.local_name();
                let name = std::str::from_utf8(qn.as_ref())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                state.on_tag_open(OpenTag {
                    name: &name,
                    el: e,
                    reader: &reader,
                    is_empty: false,
                });
            }
            Ok(Event::Empty(ref e)) => {
                let qn = e.local_name();
                let name = std::str::from_utf8(qn.as_ref())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                state.on_tag_open(OpenTag {
                    name: &name,
                    el: e,
                    reader: &reader,
                    is_empty: true,
                });
            }
            Ok(Event::Text(e)) => {
                if state.in_item {
                    if let Ok(val) = e.unescape() {
                        apply_item_text(&mut state.current, &state.current_tag, val.trim());
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if state.in_item {
                    if let Ok(val) = std::str::from_utf8(e.as_ref()) {
                        apply_item_text(&mut state.current, &state.current_tag, val.trim());
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                let qn = e.local_name();
                let name = std::str::from_utf8(qn.as_ref())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                state.on_tag_close(&name);
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }

    if !state.saw_rss_or_caps {
        return None;
    }
    Some(state.items)
}

fn handle_item_attrs(
    item: &mut XmlItem,
    tag_name: &str,
    el: &BytesStart<'_>,
    reader: &Reader<&[u8]>,
) {
    if tag_name == "enclosure" {
        parse_enclosure_attrs(item, el, reader);
    } else if tag_name == "attr" {
        parse_torznab_attr(item, el, reader);
    }
}

fn parse_enclosure_attrs(item: &mut XmlItem, el: &BytesStart<'_>, reader: &Reader<&[u8]>) {
    for attr in el.attributes().flatten() {
        let k = std::str::from_utf8(attr.key.local_name().as_ref())
            .unwrap_or("")
            .to_ascii_lowercase();
        let Ok(v) = attr.decode_and_unescape_value(reader.decoder()) else {
            continue;
        };
        if k == "url" {
            item.enclosure_url = v.trim().to_string();
        } else if k == "length" {
            if let Ok(n) = v.trim().parse::<u64>() {
                item.enclosure_len = n;
            }
        }
    }
}

fn parse_torznab_attr(item: &mut XmlItem, el: &BytesStart<'_>, reader: &Reader<&[u8]>) {
    let mut attr_name = String::new();
    let mut attr_val = String::new();
    for attr in el.attributes().flatten() {
        let k = std::str::from_utf8(attr.key.local_name().as_ref())
            .unwrap_or("")
            .to_ascii_lowercase();
        let Ok(v) = attr.decode_and_unescape_value(reader.decoder()) else {
            continue;
        };
        if k == "name" {
            attr_name = v.trim().to_ascii_lowercase();
        } else if k == "value" {
            attr_val = v.trim().to_string();
        }
    }
    match attr_name.as_str() {
        "seeders" => {
            if let Ok(n) = attr_val.parse::<u64>() {
                item.seeders = n;
            }
        }
        "peers" | "leechers" => {
            if let Ok(n) = attr_val.parse::<u64>() {
                item.peers = n;
            }
        }
        "size" => {
            if let Ok(n) = attr_val.parse::<u64>() {
                item.size = n;
            }
        }
        "infohash" => {
            if let Some(h) = extract_infohash(&attr_val) {
                item.infohash = Some(h);
            }
        }
        "magneturl" if !attr_val.is_empty() => {
            item.magnet = Some(attr_val);
        }
        "category" => {
            if let Ok(cat) = attr_val.parse::<u32>() {
                if cat > 0 && !item.categories.contains(&cat) {
                    item.categories.push(cat);
                }
            }
        }
        _ => {}
    }
}

fn apply_item_text(item: &mut XmlItem, tag_name: &str, val: &str) {
    if val.is_empty() {
        return;
    }
    match tag_name {
        "title" => item.title = val.to_string(),
        "link" => item.link = val.to_string(),
        "guid" => item.guid = val.to_string(),
        "size" => {
            if item.size == 0 {
                if let Ok(n) = val.parse::<u64>() {
                    item.size = n;
                }
            }
        }
        "jackettindexer" | "indexer" if item.tracker.is_none() => {
            item.tracker = Some(val.to_string());
        }
        "category" => {
            if let Ok(cat) = val.parse::<u32>() {
                if cat > 0 && !item.categories.contains(&cat) {
                    item.categories.push(cat);
                }
            }
        }
        _ => {}
    }
}

fn finalize_xml_item(item: &XmlItem) -> Option<SearchReleaseHit> {
    let title = item.title.trim();
    if title.is_empty() {
        return None;
    }
    let mut magnet = item.magnet.clone();
    let mut link = None;
    for candidate in [&item.link, &item.enclosure_url, &item.guid] {
        let c = candidate.trim();
        if c.is_empty() {
            continue;
        }
        if c.to_ascii_lowercase().starts_with("magnet:") {
            if magnet.is_none() {
                magnet = Some(c.to_string());
            }
        } else if link.is_none() && (c.starts_with("http://") || c.starts_with("https://")) {
            link = Some(c.to_string());
        }
    }
    let hash = item
        .infohash
        .clone()
        .or_else(|| magnet.as_deref().and_then(extract_infohash))
        .or_else(|| extract_infohash(&item.guid))
        .or_else(|| extract_infohash(&item.link));

    if magnet.is_none() && link.is_none() && hash.is_none() {
        return None;
    }
    let size_bytes = if item.size > 0 {
        item.size
    } else if item.enclosure_len > 0 {
        item.enclosure_len
    } else {
        magnet.as_deref().and_then(extract_magnet_xl).unwrap_or(0)
    };
    Some(SearchReleaseHit {
        title: title.to_string(),
        magnet,
        link,
        hash,
        size_bytes,
        seeders: item.seeders,
        peers: item.peers,
        tracker: item.tracker.clone(),
        quality: None,
        dynamic_range: None,
        voices: None,
        categories: item.categories.clone(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn parses_torznab_xml_and_base32_hashes() {
        // Base32 BTIH (32 A's -> 20 zero bytes -> 40 '0' hex)
        let xml = br#"<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
          <channel>
            <item>
              <title>Dune Remux</title>
              <link>magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA</link>
              <enclosure url="https://idx.test/dl.torrent" length="9000" type="application/x-bittorrent" />
              <torznab:attr name="seeders" value="77" />
              <torznab:attr name="peers" value="12" />
              <torznab:attr name="size" value="9500" />
              <torznab:attr name="category" value="2000" />
              <category>5000</category>
            </item>
          </channel>
        </rss>"#;
        let x_hits = parse_torznab_xml(xml).unwrap();
        assert_eq!(x_hits.len(), 1);
        assert_eq!(
            x_hits[0].hash.as_deref(),
            Some("0000000000000000000000000000000000000000")
        );
        assert_eq!(x_hits[0].size_bytes, 9500);
        assert_eq!(x_hits[0].seeders, 77);
        assert_eq!(x_hits[0].categories, vec![2000, 5000]);
    }

    #[test]
    fn empty_rss_and_caps_xml_parse_as_valid_empty_lists() {
        assert_eq!(
            parse_torznab_xml(br#"<rss version="2.0"><channel/></rss>"#),
            Some(vec![])
        );
        assert_eq!(
            parse_torznab_xml(br#"<?xml version="1.0"?><caps><searching/></caps>"#),
            Some(vec![])
        );
        assert_eq!(parse_torznab_xml(br#"{"not":"xml"}"#), None);
    }
}
