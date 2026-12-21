//! 2.6.4 `util/test/media.test.ts` (#69730): which files count as session assets, and the files a reply names.

use oc_core::asset_media::{AssetType, asset_mime, asset_type, file_url_path, host_flavor, mentioned_assets, network_path};

fn files_in(text: &str, directory: &str, home: &str) -> Vec<(String, Vec<String>)> {
    mentioned_assets(&[text], directory, Some(home)).remove(0).into_iter().map(|m| (m.text, m.candidates)).collect()
}

fn files(text: &str) -> Vec<(String, Vec<String>)> {
    files_in(text, "/work/app", "/home/me")
}

fn pair(text: &str, candidates: &[&str]) -> (String, Vec<String>) {
    (text.to_string(), candidates.iter().map(|c| c.to_string()).collect())
}

#[test]
fn names_images_videos_and_audio_in_code_words_and_links_each_once() {
    assert_eq!(
        files("Saved `out/a.png`, then out/a.png again, [the clip](renders/clip.mp4) and voice.mp3. Not notes.md."),
        [
            pair("out/a.png", &["/work/app/out/a.png"]),
            pair("renders/clip.mp4", &["/work/app/renders/clip.mp4"]),
            pair("voice.mp3", &["/work/app/voice.mp3"]),
        ]
    );
}

#[test]
fn tries_the_forms_agents_get_wrong_after_the_path_as_written() {
    assert_eq!(
        files("`/out/a.png` and `app/out/b.png` and `/tmp/app/c.png`"),
        [
            pair("/out/a.png", &["/out/a.png", "/work/app/out/a.png"]),
            pair("app/out/b.png", &["/work/app/app/out/b.png", "/work/app/out/b.png"]),
            pair("/tmp/app/c.png", &["/tmp/app/c.png", "/work/app/tmp/app/c.png", "/work/app/c.png"]),
        ]
    );
}

#[test]
fn looks_for_a_bare_name_in_the_folder_named_before_it_first() {
    assert_eq!(
        files("Wrote to `~/renders/`:\n- `a.png`\n- `/abs/b.png`"),
        [pair("a.png", &["/home/me/renders/a.png", "/work/app/a.png"]), pair("/abs/b.png", &["/abs/b.png", "/work/app/abs/b.png"])]
    );
}

#[test]
fn lists_each_text_on_its_own_carrying_a_folder_named_in_one_into_the_next() {
    let fence = "```";
    let code = format!("{fence}sh\nopen c.png");
    let texts = ["Wrote to `~/renders/`, see `a.png`.", "Again `a.png` and `b.png`.", code.as_str(), "Then `d.png`."];
    let found: Vec<Vec<(String, String)>> = mentioned_assets(&texts, "/work/app", Some("/home/me"))
        .into_iter()
        .map(|mentions| mentions.into_iter().map(|m| (m.text, m.candidates[0].clone())).collect())
        .collect();
    let p = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(
        found,
        vec![
            vec![p("a.png", "/home/me/renders/a.png")],
            vec![p("a.png", "/home/me/renders/a.png"), p("b.png", "/home/me/renders/b.png")],
            // A code block left open ends with its text.
            vec![],
            vec![p("d.png", "/home/me/renders/d.png")],
        ]
    );
}

#[test]
fn skips_mentions_flags_globs_other_schemes_and_other_hosts() {
    assert_eq!(
        files("`@shot.png` `-o.mp4` `*.png` https://x.dev/a.png media:abc.png //host/a.png `gpu:/a.png` file:///work/app/ok.png"),
        [pair("file:///work/app/ok.png", &["/work/app/ok.png"])]
    );
}

#[test]
fn names_documents_and_no_text_file() {
    assert_eq!(
        files("Wrote `report.pdf`, deck.pptx and [the sheet](out/q3.xlsx). Not `notes.md`, notes.txt or `src/app.ts`."),
        [
            pair("report.pdf", &["/work/app/report.pdf"]),
            pair("deck.pptx", &["/work/app/deck.pptx"]),
            pair("out/q3.xlsx", &["/work/app/out/q3.xlsx"]),
        ]
    );
}

#[test]
fn reads_windows_server_paths_in_their_own_flavor() {
    assert_eq!(files_in("`C:\\proj\\out\\a.png`", "C:\\proj", "/home/me"), [pair("C:\\proj\\out\\a.png", &["C:\\proj\\out\\a.png"])]);
}

#[test]
fn leaves_code_blocks_out() {
    let fence = "```";
    let text = ["Made `a.png`.", &format!("{fence}sh"), "ffmpeg -i in.mov out.mp4", fence, "And `b.png`."].join("\n");
    assert_eq!(files(&text), [pair("a.png", &["/work/app/a.png"]), pair("b.png", &["/work/app/b.png"])]);
}

#[test]
fn reads_the_mime_type_or_the_name_when_the_mime_type_is_generic() {
    assert_eq!(asset_type("image/png", None), Some(AssetType::Image));
    assert_eq!(asset_type("video/quicktime", None), Some(AssetType::Video));
    assert_eq!(asset_type("audio/mpeg", None), Some(AssetType::Audio));
    assert_eq!(asset_type("text/plain", Some("a.png")), None);
    assert_eq!(asset_type("application/octet-stream", Some("a.mov")), Some(AssetType::Video));
    assert_eq!(asset_type("audio/ogg; codecs=opus", None), Some(AssetType::Audio));
    assert_eq!(asset_type("", Some("IMG_0001.HEIC")), Some(AssetType::Image));
    assert_eq!(asset_type("", Some("take.mkv")), Some(AssetType::Video));
    assert_eq!(asset_type("", Some("memo.caf")), Some(AssetType::Audio));
}

#[test]
fn reads_documents_and_no_text_file_by_mime_type_or_name() {
    let documents = [
        ("a.pdf", "application/pdf"),
        ("a.doc", "application/msword"),
        ("a.docx", "application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        ("a.xls", "application/vnd.ms-excel"),
        ("a.xlsx", "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        ("a.ppt", "application/vnd.ms-powerpoint"),
        ("a.pptx", "application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        ("a.rtf", "application/rtf"),
        ("a.odt", "application/vnd.oasis.opendocument.text"),
        ("a.ods", "application/vnd.oasis.opendocument.spreadsheet"),
        ("a.odp", "application/vnd.oasis.opendocument.presentation"),
        ("a.epub", "application/epub+zip"),
        ("a.pages", "application/vnd.apple.pages"),
        ("a.numbers", "application/vnd.apple.numbers"),
        ("a.key", "application/vnd.apple.keynote"),
        ("a.zip", "application/zip"),
    ];
    for (name, mime) in documents {
        assert_eq!(asset_mime(&name.to_uppercase(), host_flavor()), Some(mime));
        assert_eq!(asset_type(mime, None), Some(AssetType::Document));
        assert_eq!(asset_type("application/octet-stream", Some(name)), Some(AssetType::Document));
    }
    for mime in [
        "application/x-iwork-pages-sffpages",
        "application/x-iwork-numbers-sffnumbers",
        "application/x-iwork-keynote-sffkey",
        "application/x-iwork-keynote-sffkeynote",
    ] {
        assert_eq!(asset_type(mime, None), Some(AssetType::Document));
    }
    assert_eq!(asset_type("text/rtf", None), Some(AssetType::Document));
    assert_eq!(asset_type("application/x-zip-compressed", None), Some(AssetType::Document));
    for name in ["a.md", "a.txt", "a.ts", "a.json", "a.html"] {
        assert_eq!(asset_mime(name, host_flavor()), None);
        assert_eq!(asset_type("", Some(name)), None);
    }
    assert_eq!(asset_type("text/markdown", Some("a.md")), None);
    assert_eq!(asset_type("text/plain", Some("a.pdf")), None);
    assert_eq!(asset_type("application/json", None), None);
}

#[test]
fn tells_paths_on_another_host_from_the_servers_own() {
    assert_eq!(["\\\\host\\share\\a.png", "//host/share/a.png", "\\\\?\\C:\\a.png"].map(network_path), [true, true, true]);
    assert_eq!(["/work/a.png", "C:\\work\\a.png", "a.png"].map(network_path), [false, false, false]);
}

/// `URL.parse` as the index reads a `file:` URL: a drive keeps no leading slash, `////host` is a path, and a host, a
/// fragment or a malformed escape names nothing.
#[test]
fn reads_file_urls_as_server_paths() {
    assert_eq!(file_url_path("file:///C:/proj/out/a.png").as_deref(), Some("C:/proj/out/a.png"));
    assert_eq!(file_url_path("file:////evil/share/a.png").as_deref(), Some("//evil/share/a.png"));
    assert_eq!(file_url_path("file:///work/a%20b.png").as_deref(), Some("/work/a b.png"));
    assert_eq!(file_url_path("file://host/a.png"), None);
    assert_eq!(file_url_path("file:///README.md#.mp4"), None);
    assert_eq!(file_url_path("file:///a%E0%A4%A.png"), None);
}
