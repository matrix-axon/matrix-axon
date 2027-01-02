//! Changes to an image pack and to the list of enabled packs, applied to the
//! raw JSON the homeserver holds (ADR 0156 sections 5 and 6), so that fields
//! Axon does not know are written back as they were.

use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::{Map, Value};
use thiserror::Error;

use super::{
    reaction_shortcode, sticker_info, PackUsage, MAX_ENABLED_PACKS, MAX_PACK_IMAGES, MAX_PACK_NAME,
    MAX_PACK_TEXT,
};

/// The most a pack's content may take, as canonical JSON. Matrix allows an
/// event 64 KiB in all; the rest is for what the homeserver adds around the
/// content: the IDs, hashes, signatures, and previous and auth events.
pub const MAX_PACK_CONTENT_BYTES: usize = 60 * 1024;

/// The longest shortcode the specification allows, in bytes.
const MAX_SHORTCODE: usize = 100;

/// Why a pack was not changed. Nothing was written.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PackError {
    #[error("{0}")]
    Invalid(String),
    /// These shortcodes already name another image, and the edit did not ask
    /// to replace it.
    #[error("shortcodes already in use in this pack: {}", .0.join(", "))]
    ShortcodesTaken(Vec<String>),
    /// These shortcodes were to be renamed, and the pack has none of them,
    /// because someone else renamed or removed them.
    #[error("shortcodes not in this pack: {}", .0.join(", "))]
    ShortcodesMissing(Vec<String>),
    #[error("{0}")]
    TooLarge(String),
}

fn invalid<T>(message: impl Into<String>) -> Result<T, PackError> {
    Err(PackError::Invalid(message.into()))
}

/// An image to put in a pack.
#[derive(Debug, Clone)]
pub struct NewImage {
    pub shortcode: String,
    pub url: String,
    /// `None` keeps the description of an image this replaces.
    pub body: Option<String>,
    /// `None` keeps the metadata of an image with the same `url`, and drops
    /// that of any other image this replaces.
    pub info: Option<Value>,
}

/// A change to one piece of a pack's text: `None` keeps it, `Some(None)`
/// removes it.
pub type TextChange = Option<Option<String>>;

/// Changes to one pack. Removals apply first, then the renames all at once,
/// then the images to set, so an edit can reuse a shortcode it frees.
#[derive(Debug, Clone, Default)]
pub struct PackEdit {
    pub display_name: TextChange,
    pub avatar_url: TextChange,
    pub attribution: TextChange,
    /// Also removes the usage the drafts kept on each image, which would
    /// otherwise win over this.
    pub usage: Option<PackUsage>,
    pub set: Vec<NewImage>,
    /// Source keys. One the pack does not have is already removed.
    pub remove: Vec<String>,
    /// Source key, then the new shortcode.
    pub rename: Vec<(String, String)>,
    /// Let `set` and `rename` take a shortcode from another image.
    pub replace: bool,
}

/// A pack to create.
#[derive(Debug, Clone)]
pub struct NewPack {
    /// The room to put it in, or `None` for the user's own (ADR 0156 section 2).
    pub room_id: Option<String>,
    /// Chosen by the client, which sends the same one when it retries.
    pub state_key: String,
    pub edit: PackEdit,
    /// Enable it in every room. A pack of the user's own always is.
    pub enable: bool,
}

/// A pack as an edit left it on the homeserver.
#[derive(Debug, Clone)]
pub struct WrittenPack {
    pub room_id: String,
    pub event_type: String,
    pub state_key: String,
    /// `None` when nothing was written, because it already was as asked.
    pub event_id: Option<String>,
    pub content: Value,
}

/// Which kinds of pack state an account may send in a room.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackPermissions {
    pub stable: bool,
    pub legacy: bool,
}

/// An image checked for use in a pack (ADR 0156 section 5).
#[derive(Debug, Clone)]
pub struct PackUpload {
    pub bytes: Vec<u8>,
    /// Recognized from the bytes, whatever the client declared.
    pub mimetype: &'static str,
    pub width: u32,
    pub height: u32,
}

/// The specification's shortcode grammar. Only what is written has to follow
/// it: a pack from another client keeps the shortcodes it has.
pub fn is_valid_shortcode(shortcode: &str) -> bool {
    !shortcode.is_empty()
        && shortcode.len() <= MAX_SHORTCODE
        && shortcode
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn check_text(what: &str, text: &str, limit: usize) -> Result<(), PackError> {
    if text.len() > limit {
        return invalid(format!("{what} must be at most {limit} bytes"));
    }
    if text.chars().any(char::is_control) {
        return invalid(format!("{what} must not contain control characters"));
    }
    Ok(())
}

fn check_mxc(what: &str, url: &str) -> Result<(), PackError> {
    if crate::media::parse_mxc(url).is_none() {
        return invalid(format!("{what} must be an mxc:// URI"));
    }
    Ok(())
}

impl PackEdit {
    /// Everything that can be checked without the pack: the reader's limits,
    /// so that Axon never writes a pack it would not show, and an edit that
    /// contradicts itself.
    pub fn validate(&self) -> Result<(), PackError> {
        for (what, change, limit) in [
            ("display_name", &self.display_name, MAX_PACK_NAME),
            ("attribution", &self.attribution, MAX_PACK_TEXT),
        ] {
            if let Some(Some(text)) = change {
                check_text(what, text, limit)?;
            }
        }
        if let Some(Some(url)) = &self.avatar_url {
            check_mxc("avatar_url", url)?;
        }
        if self.usage.is_some_and(|u| !u.emoticon && !u.sticker) {
            return invalid("usage must name emoticon, sticker or both");
        }
        let mut targets = HashSet::new();
        for shortcode in self
            .set
            .iter()
            .map(|image| &image.shortcode)
            .chain(self.rename.iter().map(|(_, to)| to))
        {
            if !is_valid_shortcode(shortcode) {
                return invalid(format!(
                    "shortcode {shortcode:?} must be 1 to {MAX_SHORTCODE} letters, digits, hyphens or underscores"
                ));
            }
            if !targets.insert(shortcode) {
                return invalid(format!("shortcode {shortcode:?} is given to two images"));
            }
        }
        for image in &self.set {
            check_mxc("url", &image.url)?;
            if let Some(body) = &image.body {
                check_text("body", body, MAX_PACK_TEXT)?;
            }
            if image
                .info
                .as_ref()
                .is_some_and(|i| sticker_info(i).is_none())
            {
                return invalid(format!("info of {:?} is not valid", image.shortcode));
            }
        }
        let mut sources: HashSet<&String> = self.remove.iter().collect();
        for (from, _) in &self.rename {
            if !sources.insert(from) {
                return invalid(format!(
                    "shortcode {from:?} is renamed twice, or renamed and removed"
                ));
            }
        }
        Ok(())
    }

    /// The content of a new pack made of this edit.
    pub fn new_pack(&self) -> Result<Value, PackError> {
        self.apply(&Value::Object(Map::from_iter([(
            "images".to_owned(),
            Value::Object(Map::new()),
        )])))
    }

    /// `content` with this edit applied. Refuses content that is not a pack,
    /// rather than replacing what another client meant by it.
    pub fn apply(&self, content: &Value) -> Result<Value, PackError> {
        self.validate()?;
        let before = content;
        let Value::Object(mut content) = content.clone() else {
            return invalid("the pack's content is not an object");
        };
        let mut images = match content.remove("images") {
            None => Map::new(),
            Some(Value::Object(images)) => images,
            Some(_) => return invalid("the pack's images are not an object"),
        };
        self.edit_images(&mut images)?;
        if self.usage.is_some() {
            for image in images.values_mut().filter_map(Value::as_object_mut) {
                image.remove("usage");
            }
        }
        content.insert("images".to_owned(), Value::Object(images));
        self.edit_fields(&mut content);

        let content = Value::Object(content);
        let bytes = content.to_string().len();
        // Another client can have written a larger pack, which may still shrink.
        if bytes > MAX_PACK_CONTENT_BYTES && bytes > before.to_string().len() {
            return Err(PackError::TooLarge(format!(
                "the pack takes {bytes} bytes and can have at most {MAX_PACK_CONTENT_BYTES}; remove images or shorten their names"
            )));
        }
        Ok(content)
    }

    fn edit_images(&self, images: &mut Map<String, Value>) -> Result<(), PackError> {
        for key in &self.remove {
            images.remove(key);
        }

        let mut moved = Vec::with_capacity(self.rename.len());
        let mut missing = Vec::new();
        for (from, to) in &self.rename {
            match images.remove(from) {
                Some(image) => moved.push((to, image)),
                None => missing.push(from.clone()),
            }
        }
        if !missing.is_empty() {
            return Err(PackError::ShortcodesMissing(missing));
        }

        // The reader trims names, so a key that reads as a shortcode takes it.
        let mut holders: HashMap<String, Vec<String>> = HashMap::new();
        for key in images.keys() {
            if let Some(name) = reaction_shortcode(key) {
                holders
                    .entry(name.to_owned())
                    .or_default()
                    .push(key.clone());
            }
        }
        // An image set again as it already is, by a retry, takes nothing. That
        // needs the shortcode to name only that image: another key that reads
        // as it holds a different one, which setting this would remove.
        let holds = |images: &Map<String, Value>, shortcode: &str, url: &str| {
            holders
                .get(shortcode)
                .is_some_and(|keys| keys.len() == 1 && keys[0] == shortcode)
                && images
                    .get(shortcode)
                    .is_some_and(|image| image.get("url").and_then(Value::as_str) == Some(url))
        };
        if !self.replace {
            let taken: BTreeSet<String> = self
                .set
                .iter()
                .filter(|new| !holds(images, &new.shortcode, &new.url))
                .map(|new| &new.shortcode)
                .chain(moved.iter().map(|(to, _)| *to))
                .filter(|shortcode| holders.contains_key(*shortcode))
                .cloned()
                .collect();
            if !taken.is_empty() {
                return Err(PackError::ShortcodesTaken(taken.into_iter().collect()));
            }
        }

        let clear = |images: &mut Map<String, Value>, shortcode: &str| {
            let mut replaced: Vec<Value> = holders
                .get(shortcode)
                .into_iter()
                .flatten()
                .filter_map(|key| images.remove(key))
                .collect();
            // The reader shows the first usable one, so that is the image whose
            // description the user saw.
            let shown = replaced
                .iter()
                .position(|image| image.get("url").is_some_and(Value::is_string))
                .unwrap_or(0);
            (!replaced.is_empty()).then(|| replaced.swap_remove(shown))
        };
        for (to, image) in moved {
            clear(images, to);
            images.insert(to.clone(), image);
        }
        let mut added = false;
        for new in &self.set {
            let replaced = clear(images, &new.shortcode);
            added |= replaced.is_none();
            images.insert(new.shortcode.clone(), new.over(replaced));
        }
        if added && images.len() > MAX_PACK_IMAGES {
            return Err(PackError::TooLarge(format!(
                "a pack can have at most {MAX_PACK_IMAGES} images, and this one would have {}",
                images.len()
            )));
        }
        Ok(())
    }

    fn edit_fields(&self, content: &mut Map<String, Value>) {
        let usage = self.usage.map(|usage| {
            let names = [("emoticon", usage.emoticon), ("sticker", usage.sticker)];
            Value::from_iter(names.iter().filter(|(_, on)| *on).map(|(name, _)| *name))
        });
        let text = |change: &TextChange| change.clone().map(|text| text.map(Value::String));
        let changes: Vec<(&str, Option<Value>)> = [
            ("display_name", text(&self.display_name)),
            ("avatar_url", text(&self.avatar_url)),
            ("attribution", text(&self.attribution)),
            ("usage", usage.map(Some)),
        ]
        .into_iter()
        .filter_map(|(field, change)| Some((field, change?)))
        .collect();
        if changes.is_empty() {
            return;
        }
        let fields = content
            .entry("pack")
            .or_insert_with(|| Value::Object(Map::new()));
        if !fields.is_object() {
            // Nothing reads any other shape.
            *fields = Value::Object(Map::new());
        }
        if let Value::Object(fields) = fields {
            for (field, value) in changes {
                match value {
                    Some(value) => fields.insert(field.to_owned(), value),
                    None => fields.remove(field),
                };
            }
        }
    }
}

impl NewImage {
    /// The entry for this image in place of `replaced`, keeping the fields of
    /// that entry that Axon does not know.
    fn over(&self, replaced: Option<Value>) -> Value {
        let mut image = match replaced {
            Some(Value::Object(image)) => image,
            _ => Map::new(),
        };
        let same = image.get("url").and_then(Value::as_str) == Some(&self.url);
        image.insert("url".to_owned(), self.url.clone().into());
        if let Some(body) = &self.body {
            image.insert("body".to_owned(), body.clone().into());
        }
        match self.info.as_ref().and_then(sticker_info) {
            Some(info) => {
                // Another client's thumbnail of the same image still fits it.
                match (image.get_mut("info"), info) {
                    (Some(Value::Object(old)), Value::Object(new)) if same => old.extend(new),
                    (_, info) => {
                        image.insert("info".to_owned(), info);
                    }
                }
            }
            None if !same => {
                image.remove("info");
            }
            None => {}
        }
        Value::Object(image)
    }
}

/// An enabled list's `rooms`, as far as it is readable.
fn rooms(list: &Map<String, Value>) -> Option<&Map<String, Value>> {
    list.get("rooms").and_then(Value::as_object)
}

/// Whether `list` has room to enable one more pack, or has this one already.
/// Without a room, the pack is found by its state key alone, which is only
/// right for a key that is unique.
pub fn can_enable(list: &Map<String, Value>, room_id: Option<&str>, state_key: &str) -> bool {
    let enabled = rooms(list).is_some_and(|rooms| {
        rooms.iter().any(|(room, packs)| {
            room_id.is_none_or(|room_id| room_id == room)
                && packs.get(state_key).is_some_and(Value::is_object)
        })
    });
    enabled
        || with_enabled(list, room_id.unwrap_or_default(), state_key, true)
            .is_none_or(|list| !enables_too_many(&list))
}

/// `list`, the content of either kind of enabled list, with one pack enabled
/// or disabled and everything else as it was. `None` when it already is as
/// asked.
///
/// A room left with no packs is dropped: the specification does not say what
/// an empty one means.
pub fn with_enabled(
    list: &Map<String, Value>,
    room_id: &str,
    state_key: &str,
    enabled: bool,
) -> Option<Map<String, Value>> {
    let entry = rooms(list)
        .and_then(|rooms| rooms.get(room_id))
        .and_then(Value::as_object)
        .and_then(|packs| packs.get(state_key));
    let mut list = list.clone();
    if enabled {
        if entry.is_some_and(Value::is_object) {
            return None;
        }
        // Anything in the way that is not an object enables nothing.
        fn object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
            let value = map.entry(key).or_insert(Value::Null);
            if !value.is_object() {
                *value = Value::Object(Map::new());
            }
            value.as_object_mut().expect("just made an object")
        }
        object(object(object(&mut list, "rooms"), room_id), state_key);
    } else {
        entry?;
        let rooms = list.get_mut("rooms")?.as_object_mut()?;
        let packs = rooms.get_mut(room_id)?.as_object_mut()?;
        packs.remove(state_key);
        if packs.is_empty() {
            rooms.remove(room_id);
        }
    }
    Some(list)
}

/// Whether the reader would leave out some of `list`, which it reads only the
/// first [`MAX_ENABLED_PACKS`] entries of.
pub fn enables_too_many(list: &Map<String, Value>) -> bool {
    let entries: usize = rooms(list)
        .into_iter()
        .flat_map(Map::values)
        .filter_map(Value::as_object)
        .map(Map::len)
        .sum();
    entries > MAX_ENABLED_PACKS
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::parse_image_pack;
    use super::*;

    fn image(shortcode: &str, url: &str) -> NewImage {
        NewImage {
            shortcode: shortcode.into(),
            url: format!("mxc://example.org/{url}"),
            body: None,
            info: None,
        }
    }

    fn set(images: Vec<NewImage>) -> PackEdit {
        PackEdit {
            set: images,
            ..PackEdit::default()
        }
    }

    fn rename(pairs: &[(&str, &str)]) -> PackEdit {
        PackEdit {
            rename: pairs
                .iter()
                .map(|(from, to)| ((*from).to_owned(), (*to).to_owned()))
                .collect(),
            ..PackEdit::default()
        }
    }

    fn pack() -> Value {
        json!({
            "fi.mau.order": ["wave", "cat"],
            "pack": {"display_name": "Ours", "org.example.extra": 1},
            "images": {
                "cat": {"url": "mxc://example.org/cat", "usage": ["sticker"]},
                "wave": {
                    "url": "mxc://example.org/wave",
                    "body": "A wave",
                    "info": {"w": 1, "h": 1},
                    "org.example.extra": true,
                },
            },
        })
    }

    #[test]
    fn a_new_pack_is_what_the_reader_shows() {
        let content = PackEdit {
            display_name: Some(Some("Mine".into())),
            usage: Some(PackUsage {
                emoticon: false,
                sticker: true,
            }),
            set: vec![NewImage {
                body: Some("Hi".into()),
                info: Some(json!({"w": 2, "h": 3, "mimetype": "image/png"})),
                ..image("hi", "hi")
            }],
            ..PackEdit::default()
        }
        .new_pack()
        .unwrap();
        assert_eq!(
            content,
            json!({
                "pack": {"display_name": "Mine", "usage": ["sticker"]},
                "images": {"hi": {
                    "url": "mxc://example.org/hi",
                    "body": "Hi",
                    "info": {"w": 2, "h": 3, "mimetype": "image/png"},
                }},
            })
        );
        let read = parse_image_pack(&content).unwrap();
        assert!(!read.partial && read.unusable.is_empty());
        assert_eq!(read.images.len(), 1);
    }

    #[test]
    fn an_edit_keeps_what_it_does_not_change() {
        let edited = set(vec![image("new", "new")]).apply(&pack()).unwrap();
        let mut expected = pack();
        expected["images"]["new"] = json!({"url": "mxc://example.org/new"});
        assert_eq!(edited, expected);

        let edited = PackEdit {
            display_name: Some(None),
            attribution: Some(Some("Me".into())),
            ..PackEdit::default()
        }
        .apply(&pack())
        .unwrap();
        let mut expected = pack();
        expected["pack"] = json!({"attribution": "Me", "org.example.extra": 1});
        assert_eq!(edited, expected);
    }

    #[test]
    fn changing_usage_drops_what_each_image_declared() {
        let edit = PackEdit {
            usage: Some(PackUsage::BOTH),
            ..PackEdit::default()
        };
        let edited = edit.apply(&pack()).unwrap();
        assert_eq!(edited["pack"]["usage"], json!(["emoticon", "sticker"]));
        assert!(edited["images"]["cat"].get("usage").is_none());
        assert!(parse_image_pack(&edited)
            .unwrap()
            .images
            .iter()
            .all(|image| image.emoticon && image.sticker));
        // Any other edit leaves it.
        let edited = set(vec![image("new", "new")]).apply(&pack()).unwrap();
        assert_eq!(edited["images"]["cat"]["usage"], json!(["sticker"]));
    }

    #[test]
    fn a_taken_shortcode_is_refused_unless_replacing() {
        let mut edit = set(vec![image("wave", "other"), image("cat", "other")]);
        edit.rename = vec![];
        assert_eq!(
            edit.apply(&pack()),
            Err(PackError::ShortcodesTaken(vec![
                "cat".into(),
                "wave".into()
            ]))
        );
        edit.replace = true;
        let edited = edit.apply(&pack()).unwrap();
        // The description stays, and the old image's metadata does not.
        assert_eq!(
            edited["images"]["wave"],
            json!({
                "url": "mxc://example.org/other",
                "body": "A wave",
                "org.example.extra": true,
            })
        );

        let mut edit = rename(&[("cat", "wave")]);
        assert_eq!(
            edit.apply(&pack()),
            Err(PackError::ShortcodesTaken(vec!["wave".into()]))
        );
        edit.replace = true;
        let edited = edit.apply(&pack()).unwrap();
        assert_eq!(edited["images"].as_object().unwrap().len(), 1);
        assert_eq!(edited["images"]["wave"]["url"], "mxc://example.org/cat");
    }

    /// The reader trims names and keeps the first, so the new image would be
    /// hidden behind one whose key only looks different.
    #[test]
    fn a_shortcode_is_taken_by_a_key_that_reads_as_it() {
        let padded = json!({"images": {"\u{a0}wave": {"url": "mxc://example.org/old"}}});
        let mut edit = set(vec![image("wave", "new")]);
        assert_eq!(
            edit.apply(&padded),
            Err(PackError::ShortcodesTaken(vec!["wave".into()]))
        );
        edit.replace = true;
        assert_eq!(
            edit.apply(&padded).unwrap(),
            json!({"images": {"wave": {"url": "mxc://example.org/new"}}})
        );
        // Another client's key can be renamed or removed as it is.
        let edited = rename(&[("\u{a0}wave", "wave")]).apply(&padded).unwrap();
        assert_eq!(
            edited,
            json!({"images": {"wave": {"url": "mxc://example.org/old"}}})
        );
    }

    /// Two keys that read as one shortcode are two images, and the reader shows
    /// the first. Setting either again must not quietly drop the other.
    #[test]
    fn setting_an_image_again_does_not_drop_one_that_reads_the_same() {
        let both = json!({"images": {
            " cat": {"url": "mxc://example.org/shown", "body": "Shown", "org.example.extra": 1},
            "cat": {"url": "mxc://example.org/hidden", "body": "Hidden"},
        }});
        for url in ["shown", "hidden"] {
            let mut edit = set(vec![image("cat", url)]);
            assert_eq!(
                edit.apply(&both),
                Err(PackError::ShortcodesTaken(vec!["cat".into()])),
                "{url}"
            );
            edit.replace = true;
            assert_eq!(
                edit.apply(&both).unwrap(),
                json!({"images": {"cat": {
                    "url": format!("mxc://example.org/{url}"),
                    "body": "Shown",
                    "org.example.extra": 1,
                }}}),
                "{url}"
            );
        }
    }

    #[test]
    fn setting_the_same_image_again_is_not_a_conflict() {
        let edit = set(vec![image("new", "new")]);
        let once = edit.apply(&pack()).unwrap();
        assert_eq!(edit.apply(&once).unwrap(), once);
        // Its metadata stays when the retry names none.
        let again = set(vec![image("wave", "wave")]).apply(&pack()).unwrap();
        assert_eq!(again, pack());
    }

    /// A client may send back the `info` it was given, which leaves out what
    /// Axon does not know.
    #[test]
    fn info_sent_again_keeps_what_another_client_added() {
        let old = json!({"images": {"cat": {
            "url": "mxc://example.org/cat",
            "info": {"w": 1, "h": 1, "size": 9, "thumbnail_url": "mxc://example.org/small"},
        }}});
        let mut edit = set(vec![NewImage {
            body: Some("A cat".into()),
            info: Some(json!({"w": 2, "h": 2})),
            ..image("cat", "cat")
        }]);
        let edited = edit.apply(&old).unwrap();
        assert_eq!(edited["images"]["cat"]["body"], "A cat");
        assert_eq!(
            edited["images"]["cat"]["info"],
            json!({"w": 2, "h": 2, "size": 9, "thumbnail_url": "mxc://example.org/small"})
        );
        // None of it describes another image.
        edit.set[0].url = "mxc://example.org/other".into();
        edit.replace = true;
        let edited = edit.apply(&old).unwrap();
        assert_eq!(edited["images"]["cat"]["info"], json!({"w": 2, "h": 2}));
    }

    #[test]
    fn renames_apply_together_and_reuse_what_the_edit_frees() {
        let swapped = rename(&[("cat", "wave"), ("wave", "cat")])
            .apply(&pack())
            .unwrap();
        assert_eq!(swapped["images"]["cat"], pack()["images"]["wave"]);
        assert_eq!(swapped["images"]["wave"], pack()["images"]["cat"]);

        let mut edit = rename(&[("cat", "wave")]);
        edit.remove = vec!["wave".into(), "never-there".into()];
        edit.set = vec![image("cat", "kitten")];
        let edited = edit.apply(&pack()).unwrap();
        assert_eq!(edited["images"]["wave"]["url"], "mxc://example.org/cat");
        assert_eq!(edited["images"]["cat"]["url"], "mxc://example.org/kitten");

        assert_eq!(
            rename(&[("gone", "here")]).apply(&pack()),
            Err(PackError::ShortcodesMissing(vec!["gone".into()]))
        );
    }

    #[test]
    fn what_the_reader_would_refuse_is_not_written() {
        for shortcode in ["", "a b", "é", ":a:", &"a".repeat(101)] {
            let result = set(vec![image(shortcode, "x")]).validate();
            assert!(matches!(result, Err(PackError::Invalid(_))), "{shortcode}");
            let result = rename(&[("cat", shortcode)]).validate();
            assert!(matches!(result, Err(PackError::Invalid(_))), "{shortcode}");
        }
        assert!(is_valid_shortcode(&"a-_9".repeat(25)));
        let text = |text: String| Some(Some(text));
        for edit in [
            PackEdit {
                display_name: text("a".repeat(257)),
                ..PackEdit::default()
            },
            PackEdit {
                attribution: text("a\nb".into()),
                ..PackEdit::default()
            },
            PackEdit {
                avatar_url: text("https://example.org/a.png".into()),
                ..PackEdit::default()
            },
            PackEdit {
                usage: Some(PackUsage {
                    emoticon: false,
                    sticker: false,
                }),
                ..PackEdit::default()
            },
            set(vec![NewImage {
                url: "https://example.org/a.png".into(),
                ..image("a", "")
            }]),
            set(vec![NewImage {
                info: Some(json!({"mimetype": "image/svg+xml"})),
                ..image("a", "a")
            }]),
            set(vec![image("a", "a"), image("a", "b")]),
            rename(&[("cat", "a"), ("cat", "b")]),
            PackEdit {
                remove: vec!["cat".into()],
                ..rename(&[("cat", "a")])
            },
        ] {
            assert!(
                matches!(edit.validate(), Err(PackError::Invalid(_))),
                "{edit:?}"
            );
        }
        for content in [json!([]), json!({"images": []})] {
            assert!(matches!(
                PackEdit::default().apply(&content),
                Err(PackError::Invalid(_))
            ));
        }
    }

    fn pack_of(count: usize) -> Value {
        let images: Map<String, Value> = (0..count)
            .map(|n| (format!("i{n}"), json!({"url": "mxc://e.org/x"})))
            .collect();
        json!({ "images": images })
    }

    #[test]
    fn a_pack_stops_at_512_images_but_a_larger_one_can_shrink() {
        let add = set(vec![image("new", "new")]);
        assert!(add.apply(&pack_of(511)).is_ok());
        assert!(matches!(
            add.apply(&pack_of(512)),
            Err(PackError::TooLarge(_))
        ));
        let mut shrink = PackEdit {
            remove: vec!["i0".into()],
            ..PackEdit::default()
        };
        assert!(shrink.apply(&pack_of(600)).is_ok());
        assert!(rename(&[("i0", "first")]).apply(&pack_of(600)).is_ok());
        shrink.set = vec![image("new", "new")];
        assert!(matches!(
            shrink.apply(&pack_of(600)),
            Err(PackError::TooLarge(_))
        ));
        // Replacing an image adds none.
        let mut replace = set(vec![image("i0", "new")]);
        replace.replace = true;
        assert!(replace.apply(&pack_of(600)).is_ok());
        let over = (0..513).map(|n| image(&format!("i{n}"), "x")).collect();
        assert!(matches!(set(over).new_pack(), Err(PackError::TooLarge(_))));
    }

    #[test]
    fn a_pack_stops_at_the_event_size() {
        let images = |count: usize| {
            set((0..count)
                .map(|n| NewImage {
                    body: Some("b".repeat(1000)),
                    ..image(&format!("i{n}"), "x")
                })
                .collect())
        };
        assert!(images(50).new_pack().is_ok());
        assert!(matches!(images(70).new_pack(), Err(PackError::TooLarge(_))));

        // One that another client made larger can shrink a little at a time.
        let entry = json!({"url": "mxc://example.org/x", "body": "b".repeat(1000)});
        let larger: Map<String, Value> =
            (0..70).map(|n| (format!("i{n}"), entry.clone())).collect();
        let larger = json!({ "images": larger });
        let mut shrink = PackEdit {
            remove: vec!["i0".into()],
            ..PackEdit::default()
        };
        assert!(shrink.apply(&larger).unwrap().to_string().len() > MAX_PACK_CONTENT_BYTES);
        shrink.attribution = Some(Some("a".repeat(900)));
        assert!(shrink.apply(&larger).is_ok());
        shrink.remove.clear();
        assert!(matches!(shrink.apply(&larger), Err(PackError::TooLarge(_))));
    }

    fn list(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn enabling_changes_one_entry() {
        let before = list(json!({
            "org.example.extra": 1,
            "rooms": {"!a:hs": {"": {"fi.mau.order": 2}}, "!odd:hs": 7},
        }));
        let after = with_enabled(&before, "!a:hs", "cats", true).unwrap();
        assert_eq!(
            Value::Object(after.clone()),
            json!({
                "org.example.extra": 1,
                "rooms": {"!a:hs": {"": {"fi.mau.order": 2}, "cats": {}}, "!odd:hs": 7},
            })
        );
        assert_eq!(with_enabled(&after, "!a:hs", "cats", true), None);
        assert_eq!(with_enabled(&after, "!a:hs", "", true), None);
        assert_eq!(
            with_enabled(&after, "!a:hs", "cats", false),
            Some(before.clone())
        );
        assert_eq!(with_enabled(&before, "!b:hs", "", false), None);
        assert_eq!(with_enabled(&Map::new(), "!b:hs", "", false), None);
        // The last pack of a room takes the room with it.
        assert_eq!(
            Value::Object(with_enabled(&before, "!a:hs", "", false).unwrap()),
            json!({"org.example.extra": 1, "rooms": {"!odd:hs": 7}})
        );
    }

    #[test]
    fn enabling_replaces_only_what_enables_nothing() {
        for odd in [
            json!({}),
            json!({"rooms": []}),
            json!({"rooms": {"!a:hs": null}}),
            json!({"rooms": {"!a:hs": {"": false}}}),
        ] {
            assert_eq!(
                Value::Object(with_enabled(&list(odd), "!a:hs", "", true).unwrap()),
                json!({"rooms": {"!a:hs": {"": {}}}})
            );
        }
    }

    #[test]
    fn too_many_enabled_packs_are_noticed() {
        let of = |count: usize| {
            let packs: Map<String, Value> =
                (0..count).map(|n| (n.to_string(), json!({}))).collect();
            list(json!({"rooms": {"!a:hs": packs, "!b:hs": {"": {}}}}))
        };
        assert!(!enables_too_many(&of(255)));
        assert!(enables_too_many(&of(256)));

        assert!(can_enable(&of(254), None, "new"));
        assert!(!can_enable(&of(255), None, "new"));
        assert!(!can_enable(&of(255), Some("!b:hs"), "7"));
        // One that is enabled already takes no more room.
        assert!(can_enable(&of(255), None, "7"));
        assert!(can_enable(&of(255), Some("!a:hs"), "7"));
    }
}
