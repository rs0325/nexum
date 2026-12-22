//! デーモンが永続化前に添付へ変換する単独の Markdown メディア断片。

pub(crate) fn inline(mime: &str, data: &str) -> Option<String> {
    if data.is_empty() || data.len() > (10_usize * 1024 * 1024).div_ceil(3) * 4 {
        return None;
    }
    matches!(
        mime,
        "image/png"
            | "image/jpeg"
            | "image/webp"
            | "image/gif"
            | "video/mp4"
            | "video/webm"
            | "video/quicktime"
            | "video/ogg"
    )
    .then(|| format!("![](data:{mime};base64,{data})"))
}

pub(crate) fn local(uri: &str) -> Option<String> {
    if uri.contains(['<', '>'])
        || uri.chars().any(char::is_control)
        || uri.contains(':')
            && !uri.starts_with("file:///")
            && !std::path::Path::new(uri).is_absolute()
    {
        return None;
    }
    let path = uri.replace('\\', "/");
    if path.starts_with("//") {
        return None;
    }
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "mp4" | "m4v" | "mov" | "webm" | "ogv" | "ogg"
    )
    .then(|| format!("\n\n![](<{path}>)\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 外部参照と非対応形式を除外する() {
        assert!(local("https://example.org/a.mp4").is_none());
        assert!(inline("image/svg+xml", "AQ==").is_none());
        assert_eq!(
            local("file:///docs/a b.mp4").unwrap(),
            "\n\n![](<file:///docs/a b.mp4>)\n\n"
        );
    }
}
