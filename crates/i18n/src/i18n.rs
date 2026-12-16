//! i18n — necoder の翻訳土台。
//!
//! ARCHITECTURE §6 / UI-SPEC §10 の規律を実装する: **UI 文字列は全て [`t!`] 経由**、
//! キーは `領域.キー`、`locales/ja.yml` と `en.yml` を同梱、OS ロケールで自動選択。
//!
//! 実装ノート: rust-i18n はマクロが `crate::` スコープに閉じており、レイヤ化した多 crate
//! 構成（ui / editor_view / workspace / agent_panel が各々 `t!` を使う）に噛み合わない。
//! そこで「`t!` 境界を守ればライブラリは差し替え可能」（ARCHITECTURE §6）に従い、
//! ワークスペース内から `i18n::t!` で一様に呼べる薄い実装にした。高度な複数形などが要れば
//! この crate 内で fluent-rs 等へ差し替える（呼び出し側は不変）。

use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

/// 現在ロケールに無いキーはここへフォールバックする。
pub const FALLBACK_LOCALE: &str = "en";

/// 同梱ロケール（`領域.キー` → 文字列 に平坦化済み）。YAML はコンパイル時に埋め込む。
static LOCALES: LazyLock<HashMap<&'static str, HashMap<String, String>>> = LazyLock::new(|| {
    let mut all = HashMap::new();
    all.insert(
        "ja",
        parse_or_empty(include_str!("../../../locales/ja.yml")),
    );
    all.insert(
        "en",
        parse_or_empty(include_str!("../../../locales/en.yml")),
    );
    all
});

/// 実行時に選択中のロケール。既定は [`FALLBACK_LOCALE`]。起動時に [`init_from_os_locale`] で上書き。
static CURRENT_LOCALE: LazyLock<RwLock<String>> =
    LazyLock::new(|| RwLock::new(FALLBACK_LOCALE.to_string()));

/// Windows で先に探す、キーの後ろに付ける印（`explorer.ctx_reveal` → `explorer.ctx_reveal_windows`）。
pub const WINDOWS_KEY_SUFFIX: &str = "_windows";

/// Linux で先に探す、キーの後ろに付ける印（`explorer.ctx_reveal` → `explorer.ctx_reveal_linux`）。
pub const LINUX_KEY_SUFFIX: &str = "_linux";

/// この OS で先に探す印。macOS は元のキーが自分の文なので無い。
const PLATFORM_KEY_SUFFIX: Option<&str> = if cfg!(windows) {
    Some(WINDOWS_KEY_SUFFIX)
} else if cfg!(target_os = "macos") {
    None
} else {
    Some(LINUX_KEY_SUFFIX)
};

/// キーを現在ロケールで翻訳する。無ければ en、それも無ければキー自身を返す（画面が空にならない）。
///
/// Windows では先に `<キー>_windows`、Linux では `<キー>_linux` を探す（「Finder で表示」→
/// 「エクスプローラーで表示」「フォルダーを開く」のように、OS で呼び名が違う文言を呼び出し側の分岐なしで
/// 出し分ける）。無ければ元のキー（mac と同じ文）。
pub fn translate(key: &str) -> String {
    translate_on(&current_locale(), key, PLATFORM_KEY_SUFFIX)
}

/// [`translate`] の中身（ロケールと OS を引数で受ける＝共有のロケールに触れずに試せる）。
/// `suffix` があれば `<キー><suffix>` を先に探す（ロケール → en の順）。無ければ元のキー。
fn translate_on(locale: &str, key: &str, suffix: Option<&str>) -> String {
    let in_locale = |key: &str| lookup(locale, key).or_else(|| lookup(FALLBACK_LOCALE, key));
    if let Some(suffix) = suffix {
        if let Some(text) = in_locale(&format!("{key}{suffix}")) {
            return text;
        }
    }
    in_locale(key).unwrap_or_else(|| key.to_string())
}

/// 現在ロケールを設定する（settings やテストから）。
pub fn set_locale(locale: &str) {
    if let Ok(mut guard) = CURRENT_LOCALE.write() {
        *guard = locale.to_string();
    }
}

/// 現在ロケールのコード（例 `"ja"`）。
pub fn locale() -> String {
    current_locale()
}

/// 指定ロケールでのキーを引く（無ければ `None`）。フォールバックしない。
///
/// ロケールを横断して判定したい時に使う（例: 既定スレッド名 `スレッド1` / `Thread 1` は
/// 表示言語を切り替えた後も「まだ名前を付けていない」と見なしたい）。
pub fn translate_in(locale: &str, key: &str) -> Option<String> {
    lookup(locale, key)
}

/// 同梱している全ロケールのコード（ソート済み）。
pub fn available_locales() -> Vec<&'static str> {
    let mut locales: Vec<&'static str> = LOCALES.keys().copied().collect();
    locales.sort_unstable();
    locales
}

/// 開発用にロケールを固定する env（撮影で ja/en を撮り分ける。`NECODER_THEME` と同じ流儀）。
pub const LOCALE_OVERRIDE_VAR: &str = "NECODER_LOCALE";

/// OS の表示言語から現在ロケールを決める。起動時に一度呼ぶ。
///
/// 優先順は `NECODER_LOCALE` → **OS の表示言語** → `LC_ALL`/`LC_MESSAGES`/`LANG` →
/// [`FALLBACK_LOCALE`]。OS を先に見るのは、**macOS の GUI 起動には `LANG` が無い**ため
/// （Launch Services はシェルを経由しない＝環境変数だけだと日本語 Mac でも en に落ちる）。
/// 端末から起動した時だけ効く `LANG` を後段に残してあるのは、OS 判定が空の環境の保険。
pub fn init_from_os_locale() {
    set_locale(detect_os_locale());
}

fn detect_os_locale() -> &'static str {
    if let Ok(value) = std::env::var(LOCALE_OVERRIDE_VAR) {
        if let Some(found) = match_available(&value) {
            return found;
        }
    }
    if let Some(value) = sys_locale::get_locale() {
        if let Some(found) = match_available(&value) {
            return found;
        }
    }
    for variable in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = std::env::var(variable) {
            if let Some(found) = match_available(&value) {
                return found;
            }
        }
    }
    FALLBACK_LOCALE
}

/// ロケール表記（`ja_JP.UTF-8` / `ja-JP` / `ja`）を同梱ロケールに寄せる。
fn match_available(value: &str) -> Option<&'static str> {
    let code = value.split(['_', '.', '-']).next().unwrap_or("");
    available_locales()
        .into_iter()
        .find(|locale| *locale == code)
}

fn current_locale() -> String {
    CURRENT_LOCALE
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| FALLBACK_LOCALE.to_string())
}

fn lookup(locale: &str, key: &str) -> Option<String> {
    LOCALES.get(locale).and_then(|map| map.get(key)).cloned()
}

fn parse_or_empty(text: &str) -> HashMap<String, String> {
    match parse_locale(text) {
        Ok(map) => map,
        Err(error) => {
            // 埋め込み YAML の破損は parity/parse テストで検出する。実行時は空マップに退避し、
            // t! はキー名を返す（画面は壊れるが落ちない）。黙って握り潰さず標準エラーに残す。
            eprintln!("i18n: ロケール YAML の解析に失敗（キー名で代替）: {error}");
            HashMap::new()
        }
    }
}

fn parse_locale(text: &str) -> Result<HashMap<String, String>, serde_yaml::Error> {
    let root: serde_yaml::Value = serde_yaml::from_str(text)?;
    let mut flattened = HashMap::new();
    flatten("", &root, &mut flattened);
    Ok(flattened)
}

/// ネストした YAML マップを `領域.キー` のドット結合に平坦化する。葉はスカラのみ扱う。
fn flatten(prefix: &str, value: &serde_yaml::Value, out: &mut HashMap<String, String>) {
    match value {
        serde_yaml::Value::Mapping(map) => {
            for (raw_key, child) in map {
                let Some(segment) = raw_key.as_str() else {
                    continue;
                };
                let key = if prefix.is_empty() {
                    segment.to_string()
                } else {
                    format!("{prefix}.{segment}")
                };
                flatten(&key, child, out);
            }
        }
        serde_yaml::Value::String(text) => {
            out.insert(prefix.to_string(), text.clone());
        }
        serde_yaml::Value::Number(number) => {
            out.insert(prefix.to_string(), number.to_string());
        }
        serde_yaml::Value::Bool(flag) => {
            out.insert(prefix.to_string(), flag.to_string());
        }
        _ => {}
    }
}

/// UI 文字列を引く。`t!("領域.キー")` か、`%{名前}` を差し替える `t!("領域.キー", "名前" => 値)`。
///
/// ```
/// i18n::set_locale("en");
/// assert_eq!(i18n::t!("app.name"), "necoder");
/// ```
#[macro_export]
macro_rules! t {
    ($key:expr $(,)?) => {
        $crate::translate($key)
    };
    ($key:expr, $($name:literal => $value:expr),+ $(,)?) => {{
        let mut translated = $crate::translate($key);
        $(
            translated = translated.replace(
                ::std::concat!("%{", $name, "}"),
                &::std::string::ToString::to_string(&$value),
            );
        )+
        translated
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_locales_parse() {
        assert!(parse_locale(include_str!("../../../locales/ja.yml")).is_ok());
        assert!(parse_locale(include_str!("../../../locales/en.yml")).is_ok());
    }

    /// Windows 向けの文（`<キー>_windows`）は、その OS でだけ元の文に代わる。無いキーは元のまま。
    /// 共有のロケール（`set_locale`）には触れない（並列で走るほかの試験とぶつかって時々落ちていた）。
    #[test]
    fn windows_wording_replaces_the_common_one_only_on_windows() {
        for locale in ["ja", "en"] {
            let common = translate_in(locale, "explorer.ctx_reveal").expect("共通の文");
            let windows =
                translate_in(locale, "explorer.ctx_reveal_windows").expect("Windows の文");
            assert_ne!(common, windows);
            assert_eq!(translate_on(locale, "explorer.ctx_reveal", Some(WINDOWS_KEY_SUFFIX)), windows);
            assert_eq!(translate_on(locale, "explorer.ctx_reveal", None), common);
            // Windows 版の無いキーは、どちらの OS でも元の文。
            let new_file = translate_in(locale, "explorer.ctx_new_file").expect("共通の文");
            assert_eq!(translate_on(locale, "explorer.ctx_new_file", Some(WINDOWS_KEY_SUFFIX)), new_file);
            assert_eq!(translate_on(locale, "explorer.ctx_new_file", None), new_file);
        }
        // 無いキーはキーそのもの（画面が空にならない）。
        assert_eq!(
            translate_on("ja", "no.such_key", Some(WINDOWS_KEY_SUFFIX)),
            "no.such_key"
        );
    }

    /// 「Finder で表示」は Linux では「フォルダーを開く」。macOS と Windows の文はそのまま。
    #[test]
    fn linux_says_open_folder_where_mac_says_finder() {
        for (locale, linux, mac, windows) in [
            ("ja", "フォルダーを開く", "Finder で表示", "エクスプローラーで表示"),
            ("en", "Open Folder", "Reveal in Finder", "Show in File Explorer"),
        ] {
            let reveal = |suffix| translate_on(locale, "explorer.ctx_reveal", suffix);
            assert_eq!(reveal(Some(LINUX_KEY_SUFFIX)), linux);
            assert_eq!(reveal(None), mac);
            assert_eq!(reveal(Some(WINDOWS_KEY_SUFFIX)), windows);
            // Chat の一覧のメニューも同じ文。
            assert_eq!(
                translate_on(locale, "chat.reveal_folder", Some(LINUX_KEY_SUFFIX)),
                linux
            );
            // Linux 版の無いキーは元の文。
            assert_eq!(
                translate_on(locale, "explorer.ctx_new_file", Some(LINUX_KEY_SUFFIX)),
                translate_on(locale, "explorer.ctx_new_file", None)
            );
        }
        let expected = if cfg!(windows) {
            Some(WINDOWS_KEY_SUFFIX)
        } else if cfg!(target_os = "macos") {
            None
        } else {
            Some(LINUX_KEY_SUFFIX)
        };
        assert_eq!(PLATFORM_KEY_SUFFIX, expected);
    }

    #[test]
    fn ja_and_en_have_identical_keys() {
        let ja =
            parse_locale(include_str!("../../../locales/ja.yml")).expect("ja.yml が解析できる");
        let en =
            parse_locale(include_str!("../../../locales/en.yml")).expect("en.yml が解析できる");
        let mut ja_keys: Vec<&String> = ja.keys().collect();
        let mut en_keys: Vec<&String> = en.keys().collect();
        ja_keys.sort();
        en_keys.sort();
        assert_eq!(
            ja_keys, en_keys,
            "ja.yml と en.yml のキー集合が不一致（どちらかに書き忘れ）"
        );
    }

    /// 差し替えの綴りは `%{名前}` だけ。`%` を落とした `{名前}` は UI にそのまま出てしまい、
    /// キーの一致しか見ない parity テストをすり抜けるので、値の書き方として弾く。
    #[test]
    fn placeholders_are_written_with_percent() {
        for (locale, text) in [
            ("ja.yml", include_str!("../../../locales/ja.yml")),
            ("en.yml", include_str!("../../../locales/en.yml")),
        ] {
            let map = parse_locale(text).expect("解析できる");
            for (key, value) in &map {
                let bytes: Vec<char> = value.chars().collect();
                for (index, character) in bytes.iter().enumerate() {
                    if *character != '{' || (index > 0 && bytes[index - 1] == '%') {
                        continue;
                    }
                    let name: String = bytes[index + 1..]
                        .iter()
                        .take_while(|candidate| **candidate != '}')
                        .collect();
                    assert!(
                        name.is_empty()
                            || !name
                                .chars()
                                .all(|candidate| candidate.is_ascii_lowercase()
                                    || candidate == '_'),
                        "{locale} の {key} が `{{{name}}}` を書いている（`%{{{name}}}` が正しい綴り）"
                    );
                }
            }
        }
    }

    /// mac のキー記号を locale に直書きしない。Windows / Linux にそのまま出てしまうので、
    /// `%{key}` で受けて呼び出し側が `keymap_core::keystroke_label("cmd-w")` を差し込む
    /// （WINDOWS-PORT.md「locale に埋まった mac 記号」・2026-10-19）。
    #[test]
    fn no_mac_key_symbols_in_locales() {
        for (locale, text) in [
            ("ja.yml", include_str!("../../../locales/ja.yml")),
            ("en.yml", include_str!("../../../locales/en.yml")),
        ] {
            let map = parse_locale(text).expect("解析できる");
            for (key, value) in &map {
                assert!(
                    !value.contains(['⌘', '⌃', '⌥', '⇧', '⏎', '↵', '⌫']),
                    "{locale} の {key} に mac のキー記号が直書きされている（`%{{key}}` + keystroke_label で差し込む）: {value}"
                );
            }
        }
    }

    #[test]
    fn nested_keys_flatten_to_dotted() {
        let text = "explorer:\n  context:\n    open: ひらく\n";
        let map = parse_locale(text).expect("解析できる");
        assert_eq!(
            map.get("explorer.context.open").map(String::as_str),
            Some("ひらく")
        );
    }

    #[test]
    fn available_locales_lists_both_sorted() {
        assert_eq!(available_locales(), vec!["en", "ja"]);
    }

    #[test]
    fn locale_tags_match_bundled_locales() {
        // OS が返す表記は環境でまちまち（macOS は BCP-47、Linux は POSIX）。
        assert_eq!(match_available("ja_JP.UTF-8"), Some("ja"));
        assert_eq!(match_available("ja-JP"), Some("ja"));
        assert_eq!(match_available("ja"), Some("ja"));
        assert_eq!(match_available("en-US"), Some("en"));
        // 同梱していない言語は拾わない（呼び出し側が次の候補へ進める）。
        assert_eq!(match_available("fr-FR"), None);
        assert_eq!(match_available(""), None);
    }

    // ロケールはグローバル状態なので、書き換える検証はこの 1 本に集約する（並列テストでの競合回避）。
    #[test]
    fn translate_and_macro_respect_locale_and_fallback() {
        set_locale("ja");
        assert_eq!(translate("app.name"), "necoder");

        set_locale("en");
        assert_eq!(translate("app.name"), "necoder");
        assert_eq!(t!("app.name"), "necoder");

        // 未知キーはキー自身を返す（画面が空にならない）
        assert_eq!(translate("nope.missing"), "nope.missing");

        // 補間アーム: 未知キー（=キー自身）内の %{a} を差し替え
        assert_eq!(t!("x %{a}", "a" => 1), "x 1");

        // 現在ロケールに無ければ en へフォールバック
        set_locale("zz");
        assert_eq!(translate("app.name"), "necoder");

        set_locale(FALLBACK_LOCALE);
    }
}
