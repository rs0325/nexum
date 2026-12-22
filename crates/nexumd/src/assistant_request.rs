//! アシスタントの通常応答テキストからユーザーへの依頼・確認待ち・質問を検出し、
//! Inbox 起票用のカテゴリ・タイトル・要約を抽出する。

/// 検出されたユーザー依頼のカテゴリ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantRequestCategory {
    /// コマンドの実行・起動依頼。
    CommandExecution,
    /// 実機確認・動作確認・画面表示確認の依頼。
    Verification,
    /// 設定・操作・作業などのユーザーアクション依頼。
    UserAction,
    /// 判断確認・承認確認・直接の質問。
    DecisionOrQuestion,
}

impl AssistantRequestCategory {
    /// `payload_json.category` に格納する識別子を返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommandExecution => "command",
            Self::Verification => "verification",
            Self::UserAction => "action",
            Self::DecisionOrQuestion => "question",
        }
    }

    /// タイトル先頭に付与するカテゴリ接頭辞を返す。
    pub fn title_prefix(self) -> &'static str {
        match self {
            Self::CommandExecution => "コマンド実行依頼: ",
            Self::Verification => "動作確認依頼: ",
            Self::UserAction => "作業依頼: ",
            Self::DecisionOrQuestion => "確認・質問: ",
        }
    }
}

/// アシスタント応答テキストから検出された依頼情報。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedAssistantRequest {
    pub category: AssistantRequestCategory,
    /// 最大 72 文字の 1 行タイトル（カテゴリ接頭辞を含む）。
    pub title: String,
    /// Markdown の構造を保った最大 1,200 文字の抜粋。
    pub description: String,
    pub options: Vec<ExtractedChoiceOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedChoiceOption {
    pub label: String,
    pub description: Option<String>,
}

const TAIL_WINDOW_MAX_LINES: usize = 8;
const TAIL_WINDOW_MAX_CHARS: usize = 1_600;
const TITLE_MAX_CHARS: usize = 72;
const DESCRIPTION_MAX_CHARS: usize = 1_200;

// 待機ステータスキーワード（上流・下流の単一正本）
const WAITING_COMMAND_JA: &[&str] = &["実行待ち"];
const WAITING_COMMAND_EN: &[&str] = &["waiting for execution", "awaiting execution"];

const WAITING_VERIFY_JA: &[&str] = &[
    "実機確認待ち",
    "動作確認待ち",
    "ユーザー確認待ち",
    "あなたの確認待ち",
    "画面確認待ち",
    "目視確認待ち",
    "表示確認待ち",
    "確認待ち",
];
const WAITING_VERIFY_EN: &[&str] = &[
    "waiting for your verification",
    "awaiting your verification",
    "waiting for verification",
    "awaiting verification",
    "pending your verification",
    "waiting for your confirmation",
    "awaiting your confirmation",
    "pending your confirmation",
];

const WAITING_ACTION_JA: &[&str] = &[
    "ユーザー作業待ち",
    "作業待ち",
    "操作待ち",
    "入力待ち",
    "設定待ち",
    "対応待ち",
];
const WAITING_ACTION_EN: &[&str] = &[
    "action required",
    "waiting for user",
    "waiting for your",
    "awaiting user",
    "awaiting your",
    "pending user",
];

const WAITING_DECISION_JA: &[&str] = &[
    "承認待ち",
    "判断待ち",
    "回答待ち",
    "返答待ち",
    "指示待ち",
    "許可待ち",
];
const WAITING_DECISION_EN: &[&str] = &[
    "awaiting your approval",
    "awaiting your decision",
    "waiting for your approval",
    "waiting for your decision",
    "pending your approval",
    "pending your decision",
    "pending your",
];

#[derive(Debug, Clone)]
struct ProseLine {
    raw_line_idx: usize,
    text: String,
    is_heading: bool,
    in_tail_window: bool,
    has_waiting_status: bool,
}

#[derive(Debug)]
struct PreprocessedResponse {
    lines: Vec<ProseLine>,
    fenced_commands: Vec<String>,
    tail_inline_commands: Vec<String>,
}

/// アシスタント応答テキストを解析し、ユーザーへの実行依頼・確認依頼・作業依頼・質問を検出する。
///
/// 定型クロージングや完了報告のみ、コードブロック内コメント、見出しの自問自答は除外し、
/// 該当がない場合は `None` を返す。
pub fn detect_assistant_request(content: &str) -> Option<DetectedAssistantRequest> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    let prep = preprocess_response(trimmed);
    if prep.lines.is_empty() {
        return None;
    }

    // 評価対象行（末尾ウィンドウまたは明示的な待機ステータス行）から、
    // 定型クロージングを取り除いた候補文を収集する。
    let mut candidate_sentences = Vec::new();

    for line in &prep.lines {
        if !line.in_tail_window && !line.has_waiting_status {
            continue;
        }
        let cleaned_sentences = extract_non_closing_sentences(&line.text);
        if cleaned_sentences.is_empty() {
            continue;
        }
        for sentence in cleaned_sentences {
            candidate_sentences.push((sentence, line));
        }
    }

    if candidate_sentences.is_empty() {
        return None;
    }

    // コマンド候補（インラインコード優先、次に末尾側のシェルフェンス内コマンド）
    let mut all_commands: Vec<String> = Vec::new();
    for cmd in &prep.tail_inline_commands {
        if !all_commands.contains(cmd) {
            all_commands.push(cmd.clone());
        }
    }
    for cmd in prep.fenced_commands.iter().rev() {
        if !all_commands.contains(cmd) {
            all_commands.push(cmd.clone());
        }
    }

    // 1. CommandExecution
    if !all_commands.is_empty() {
        for (sentence, line) in candidate_sentences.iter().rev() {
            if line.is_heading || is_completion_report_only(sentence) {
                continue;
            }
            if is_command_execution_request(sentence, line.has_waiting_status) {
                let primary_cmd = extract_inline_commands(sentence)
                    .into_iter()
                    .next()
                    .or_else(|| all_commands.first().cloned())
                    .unwrap_or_else(|| sentence.clone());
                let title = build_title(AssistantRequestCategory::CommandExecution, &primary_cmd);
                let description = build_description(trimmed, line, Some(&primary_cmd));
                return Some(DetectedAssistantRequest {
                    options: Vec::new(),
                    category: AssistantRequestCategory::CommandExecution,
                    title,
                    description,
                });
            }
        }
    }

    // 2. Verification
    for (sentence, line) in candidate_sentences.iter().rev() {
        if line.is_heading || is_completion_report_only(sentence) {
            continue;
        }
        if is_verification_request(sentence, line.has_waiting_status) {
            let title = build_title(AssistantRequestCategory::Verification, sentence);
            let description = build_description(trimmed, line, None);
            return Some(DetectedAssistantRequest {
                options: Vec::new(),
                category: AssistantRequestCategory::Verification,
                title,
                description,
            });
        }
    }

    // 3. UserAction
    for (sentence, line) in candidate_sentences.iter().rev() {
        if line.is_heading || is_completion_report_only(sentence) {
            continue;
        }
        if is_user_action_request(sentence, line.has_waiting_status) {
            let title = build_title(AssistantRequestCategory::UserAction, sentence);
            let description = build_description(trimmed, line, None);
            return Some(DetectedAssistantRequest {
                options: Vec::new(),
                category: AssistantRequestCategory::UserAction,
                title,
                description,
            });
        }
    }

    // 4. DecisionOrQuestion
    for (sentence, line) in candidate_sentences.iter().rev() {
        if line.is_heading || is_completion_report_only(sentence) {
            continue;
        }
        if is_decision_or_question(sentence, line.has_waiting_status) {
            let title = build_title(AssistantRequestCategory::DecisionOrQuestion, sentence);
            let description = build_description(trimmed, line, None);
            return Some(DetectedAssistantRequest {
                options: extract_choices(trimmed),
                category: AssistantRequestCategory::DecisionOrQuestion,
                title,
                description,
            });
        }
    }

    None
}

fn choice_signal(line: &str) -> bool {
    let text = mask_quoted_and_inline_code(line).to_ascii_lowercase();
    [
        "どちら",
        "どれ",
        "どの案",
        "どの方式",
        "どの方針",
        "いずれか",
        "選んで",
        "選択",
        "番号で",
    ]
    .iter()
    .any(|word| text.contains(word))
        || text
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| matches!(word, "which" | "choose" | "select" | "prefer"))
}

fn list_entry(line: &str) -> Option<(char, &str)> {
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    let marker = rest.chars().next()?;
    if !matches!(
        (rest.len() == line.len(), marker),
        (true, '-' | '*' | '+') | (false, '.' | ')' | '、' | '）')
    ) {
        return None;
    }
    let body = &rest[marker.len_utf8()..];
    if marker.is_ascii() && !body.starts_with(char::is_whitespace) {
        return None;
    }
    Some((marker, body.trim()))
}

fn parse_choice(body: &str) -> Option<ExtractedChoiceOption> {
    if body.chars().count() > 200 || is_completion_report_only(body) {
        return None;
    }
    let (label, description) = [":", "：", " — ", " - "]
        .into_iter()
        .filter_map(|sep| body.split_once(sep))
        .min_by_key(|(label, _)| label.len())
        .map_or((body, None), |(l, d)| {
            (l.trim(), Some(d.trim()).filter(|s| !s.is_empty()))
        });
    if label.is_empty()
        || label.chars().count() > 80
        || looks_like_command(label.trim_matches('`'))
        || description.is_some_and(|s| {
            looks_like_command(s.trim_matches('`')) || is_completion_report_only(s)
        })
    {
        return None;
    }
    Some(ExtractedChoiceOption {
        label: label.to_owned(),
        description: description.map(str::to_owned),
    })
}

fn extract_choices(content: &str) -> Vec<ExtractedChoiceOption> {
    // ウィンドウより前に始まったフェンスと長いリストも途中から拾わない。
    let start = content.lines().count().saturating_sub(16);
    let mut fence = None;
    let mut tail = Vec::new();
    let cutoff = content
        .char_indices()
        .rev()
        .nth(TAIL_WINDOW_MAX_CHARS - 1)
        .map_or(0, |(i, _)| i);
    let mut offset = 0;
    for (i, line) in content.split_inclusive('\n').enumerate() {
        let text = line.trim();
        let visible = if let Some((ch, len)) = fence {
            if is_closing_fence(text, ch, len) {
                fence = None;
            }
            false
        } else if let Some((ch, len, _)) = detect_opening_fence(text) {
            fence = Some((ch, len));
            false
        } else {
            !text.starts_with('>') && !is_markdown_heading(text) && !text.contains('|')
        };
        if i >= start.saturating_sub(1) {
            let in_window = i >= start && offset >= cutoff;
            // 除外行は空行と区別し、選択要求との隣接を遮る。
            tail.push((visible.then_some(text), in_window));
        }
        offset += line.len();
    }
    let adjacent_signal = |index: usize| {
        let (line, in_window) = tail[index];
        in_window && line.is_some_and(|text| list_entry(text).is_none() && choice_signal(text))
    };
    let mut end = tail.len();
    while end > 0 {
        let Some((marker, _)) = tail[end - 1].0.and_then(list_entry) else {
            end -= 1;
            continue;
        };
        let mut begin = end - 1;
        while begin > 0
            && tail[begin - 1]
                .0
                .and_then(list_entry)
                .is_some_and(|(m, _)| m == marker)
        {
            begin -= 1;
        }
        if tail[begin].1
            && (2..=6).contains(&(end - begin))
            && ((0..begin)
                .rev()
                .find(|&i| tail[i].0 != Some(""))
                .is_some_and(adjacent_signal)
                || (end..tail.len())
                    .find(|&i| tail[i].0 != Some(""))
                    .is_some_and(adjacent_signal))
        {
            return tail[begin..end]
                .iter()
                .map(|&(line, _)| parse_choice(list_entry(line?)?.1))
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default();
        }
        end = begin;
    }
    Vec::new()
}

fn preprocess_response(content: &str) -> PreprocessedResponse {
    let mut prose_lines: Vec<ProseLine> = Vec::new();
    let mut fenced_commands: Vec<String> = Vec::new();

    // (fence_char, fence_len, is_shell_fence)
    let mut active_fence: Option<(char, usize, bool)> = None;
    let mut current_fence_candidates: Vec<String> = Vec::new();

    for (raw_line_idx, raw_line) in content.lines().enumerate() {
        let trimmed_start = raw_line.trim_start();

        if let Some((fence_char, fence_len, is_shell_fence)) = active_fence {
            if is_closing_fence(trimmed_start, fence_char, fence_len) {
                if is_shell_fence
                    && let Some(best_cmd) = pick_primary_fenced_command(&current_fence_candidates)
                {
                    fenced_commands.push(best_cmd);
                }
                active_fence = None;
                current_fence_candidates.clear();
            } else if is_shell_fence {
                let code_line = raw_line.trim();
                if let Some(cmd) = extract_fenced_command_line(code_line) {
                    current_fence_candidates.push(cmd);
                }
            }
            continue;
        }

        if let Some((fence_char, fence_len, is_shell_fence)) = detect_opening_fence(trimmed_start) {
            active_fence = Some((fence_char, fence_len, is_shell_fence));
            current_fence_candidates.clear();
            continue;
        }

        // 引用行・空行・Markdown テーブル区切り行を除外する。
        if trimmed_start.starts_with('>') {
            continue;
        }
        let trimmed = trimmed_start.trim_end();
        if trimmed.is_empty() || is_markdown_separator_line(trimmed) {
            continue;
        }

        let is_heading = is_markdown_heading(trimmed);
        let has_waiting_status = !is_heading && has_explicit_waiting_status(trimmed);

        prose_lines.push(ProseLine {
            raw_line_idx,
            text: trimmed.to_owned(),
            is_heading,
            in_tail_window: false,
            has_waiting_status,
        });
    }

    // 閉じられていないシェルフェンスが残っていた場合も候補を回収する。
    if let Some((_, _, true)) = active_fence
        && let Some(best_cmd) = pick_primary_fenced_command(&current_fence_candidates)
    {
        fenced_commands.push(best_cmd);
    }

    // 末尾ウィンドウ（最終 8 行または末尾 1,600 文字）をマークする。
    let mut acc_chars = 0usize;
    for (count, line) in prose_lines.iter_mut().rev().enumerate() {
        if count >= TAIL_WINDOW_MAX_LINES {
            break;
        }
        let line_chars = line.text.chars().count();
        if count > 0 && acc_chars + line_chars > TAIL_WINDOW_MAX_CHARS {
            break;
        }
        if line_chars > TAIL_WINDOW_MAX_CHARS {
            line.text = tail_chars(&line.text, TAIL_WINDOW_MAX_CHARS);
        }
        line.in_tail_window = true;
        acc_chars += line_chars;
    }

    // 末尾ウィンドウおよび待機ステータス行からインラインコマンド候補を抽出する。
    let mut tail_inline_commands = Vec::new();
    for line in prose_lines.iter().rev() {
        if !line.in_tail_window && !line.has_waiting_status {
            continue;
        }
        for cmd in extract_inline_commands(&line.text) {
            if !tail_inline_commands.contains(&cmd) {
                tail_inline_commands.push(cmd);
            }
        }
    }

    PreprocessedResponse {
        lines: prose_lines,
        fenced_commands,
        tail_inline_commands,
    }
}

/// コードフェンス開始行を検出し、`(フェンス文字, 長さ, シェル系または無指定か)` を返す。
fn detect_opening_fence(trimmed_start: &str) -> Option<(char, usize, bool)> {
    let first = trimmed_start.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed_start.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = &trimmed_start[count..];
    // インラインコード（同一行に閉じバッククォートがあるだけ）と区別する。
    if first == '`' && rest.contains('`') {
        return None;
    }
    let info_lang = rest
        .trim()
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | '{' | ':'))
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_shell = info_lang.is_empty()
        || matches!(
            info_lang.as_str(),
            "sh" | "bash"
                | "zsh"
                | "shell"
                | "console"
                | "terminal"
                | "shellsession"
                | "powershell"
                | "pwsh"
                | "ps1"
                | "cmd"
                | "bat"
                | "dos"
                | "fish"
        );
    Some((first, count, is_shell))
}

fn is_closing_fence(trimmed_start: &str, fence_char: char, min_len: usize) -> bool {
    let count = trimmed_start
        .chars()
        .take_while(|&c| c == fence_char)
        .count();
    if count < min_len {
        return false;
    }
    trimmed_start[count * fence_char.len_utf8()..]
        .trim()
        .is_empty()
}

/// 複数行シェルフェンスから代表コマンドを選ぶ。
/// `cd` / `export` 等の準備コマンドより後続の実コマンド行を優先し、なければ先頭行を返す。
fn pick_primary_fenced_command(candidates: &[String]) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    candidates
        .iter()
        .find(|cmd| !is_setup_only_shell_command(cmd))
        .or_else(|| candidates.first())
        .cloned()
}

fn is_setup_only_shell_command(cmd: &str) -> bool {
    let lower = cmd.trim_start().to_ascii_lowercase();
    lower.starts_with("cd ")
        || lower == "cd"
        || lower.starts_with("pushd ")
        || lower.starts_with("set-location ")
        || lower.starts_with("export ")
        || lower.starts_with("set ")
        || lower.starts_with("$env:")
}

fn is_markdown_heading(line: &str) -> bool {
    let hashes = line.chars().take_while(|&c| c == '#').count();
    (1..=6).contains(&hashes)
        && line[hashes..]
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace())
}

fn is_markdown_separator_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    // 水平線 `---` / `***` またはテーブル区切り `| --- | --- |`
    trimmed
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | '=' | '*' | '_' | ' ' | '\t'))
}

fn extract_fenced_command_line(line: &str) -> Option<String> {
    if line.is_empty() {
        return None;
    }
    // コメント行を除外する。
    if line.starts_with('#')
        || line.starts_with("//")
        || line.starts_with("/*")
        || line.starts_with("--")
        || line.starts_with("REM ")
        || line.starts_with("rem ")
    {
        return None;
    }
    let stripped = line
        .strip_prefix("$ ")
        .or_else(|| line.strip_prefix("> "))
        .or_else(|| line.strip_prefix("PS> "))
        .unwrap_or(line)
        .trim();
    if looks_like_command(stripped) {
        Some(stripped.to_owned())
    } else {
        None
    }
}

fn extract_inline_commands(line: &str) -> Vec<String> {
    let mut cmds = Vec::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('`') else {
            break;
        };
        let snippet = after_start[..end].trim();
        if looks_like_command(snippet) {
            cmds.push(snippet.to_owned());
        }
        rest = &after_start[end + 1..];
    }
    cmds
}

fn looks_like_command(snippet: &str) -> bool {
    if snippet.is_empty() || snippet.len() > 200 {
        return false;
    }
    let lower = snippet.to_ascii_lowercase();
    const KNOWN_COMMAND_TOKENS: &[&str] = &[
        "runclient",
        "runserver",
        "gradlew",
        "gradle ",
        "cargo ",
        "pnpm ",
        "npm ",
        "yarn ",
        "npx ",
        "git ",
        "python ",
        "python3 ",
        "pytest",
        "docker ",
        "docker-compose",
        "kubectl ",
        "ssh ",
        "make ",
        "cmake ",
        "bash ",
        "sh ",
        "pwsh ",
        "powershell ",
        "curl ",
        "uv ",
        "bun ",
        "deno ",
        "go ",
        "mvn ",
        "dotnet ",
        "flutter ",
        "swift ",
        "xcodebuild",
        "adb ",
        "./",
        ".\\",
    ];
    if KNOWN_COMMAND_TOKENS.iter().any(|tok| lower.contains(tok)) {
        return true;
    }
    // 2 トークン以上のコマンド形式（例: `mytool --check` / `app start`）
    let mut parts = snippet.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    let valid_bin = first
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '\\' | ':'));
    let looks_like_arg = second.starts_with('-')
        || second
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | '\\' | ':'));
    valid_bin && looks_like_arg
}

/// `chars[start]` が対象引用・インラインコードの開始記号である場合、
/// 同一行内の対応する閉じ記号のインデックスを返す。閉じ記号がなければ `None`。
fn find_matching_quote_end(chars: &[char], start: usize) -> Option<usize> {
    match chars[start] {
        '「' => {
            let mut depth = 1usize;
            for (idx, &ch) in chars.iter().enumerate().skip(start + 1) {
                if ch == '「' {
                    depth += 1;
                } else if ch == '」' {
                    depth -= 1;
                    if depth == 0 {
                        return Some(idx);
                    }
                }
            }
            None
        }
        '『' => {
            let mut depth = 1usize;
            for (idx, &ch) in chars.iter().enumerate().skip(start + 1) {
                if ch == '『' {
                    depth += 1;
                } else if ch == '』' {
                    depth -= 1;
                    if depth == 0 {
                        return Some(idx);
                    }
                }
            }
            None
        }
        '"' | '`' => {
            let delim = chars[start];
            chars
                .iter()
                .enumerate()
                .skip(start + 1)
                .find_map(|(idx, &ch)| (ch == delim).then_some(idx))
        }
        _ => None,
    }
}

/// 同一行内の対になる `「...」`・`『...』`・`"..."`・`` `...` `` をスペースへ置換する。
/// 閉じ記号がない未閉鎖引用や単一引用符 `'` はそのまま残す。
fn mask_quoted_and_inline_code(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(end) = find_matching_quote_end(&chars, i) {
            out.push(' ');
            i = end + 1;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// 日本語の待機キーワード直後が、名詞修飾ではなくステータス終端・ステータス述語であるかを判定する。
fn is_valid_waiting_suffix_ja(after: &str) -> bool {
    let mut rest = after.trim_start();
    rest = rest.trim_start_matches(['*', '_']).trim_start();

    if let Some(next) = rest
        .strip_prefix("状態")
        .or_else(|| rest.strip_prefix('中'))
    {
        rest = next.trim_start();
        rest = rest.trim_start_matches(['*', '_']).trim_start();
    }

    // 閉じ括弧がある場合も、括弧の外側が終端・述語であることを要求する（`（承認待ち）の〜` を除外）。
    while let Some(next) = rest.strip_prefix([')', '）', ']', '】']) {
        rest = next.trim_start();
        rest = rest.trim_start_matches(['*', '_']).trim_start();
    }

    if rest.is_empty() || rest.starts_with(['|', '。', '.', '!', '！', '?', '？']) {
        return true;
    }

    const STATUS_PREDICATES_JA: &[&str] = &[
        "です",
        "となっています",
        "になってます",
        "になっています",
        "となっております",
        "になっております",
        "となります",
        "になります",
        "のまま",
    ];
    if let Some(pred) = STATUS_PREDICATES_JA.iter().find(|&&p| rest.starts_with(p)) {
        if *pred == "のまま" {
            let after_mama = rest["のまま".len()..].trim_start();
            return after_mama.is_empty()
                || after_mama.starts_with(['|', '。', '.', '!', '！', '?', '？', 'で']);
        }
        return true;
    }

    false
}

fn contains_waiting_keyword_ja(masked: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|kw| {
        masked
            .match_indices(kw)
            .any(|(idx, matched)| is_valid_waiting_suffix_ja(&masked[idx + matched.len()..]))
    })
}

/// 「あなたの〜待ち」（例: `あなたの建築待ち` / `あなたの操作待ち`）を検出する。
fn contains_your_waiting_ja(masked: &str) -> bool {
    for (pos, _) in masked.match_indices("あなたの") {
        let after_your = &masked[pos + "あなたの".len()..];
        for (wait_pos, matched) in after_your.match_indices("待ち") {
            let between = &after_your[..wait_pos];
            if between.contains(['。', '！', '？', '|', '\n']) {
                break;
            }
            if is_valid_waiting_suffix_ja(&after_your[wait_pos + matched.len()..]) {
                return true;
            }
        }
    }
    false
}

fn has_explicit_waiting_status(line: &str) -> bool {
    let masked = mask_quoted_and_inline_code(line);
    has_explicit_waiting_status_masked(&masked)
}

fn has_explicit_waiting_status_masked(masked: &str) -> bool {
    let lower = masked.to_ascii_lowercase();
    if is_negated_waiting_status(masked, &lower) {
        return false;
    }
    if contains_your_waiting_ja(masked) {
        return true;
    }
    if contains_waiting_keyword_ja(masked, WAITING_COMMAND_JA)
        || contains_waiting_keyword_ja(masked, WAITING_VERIFY_JA)
        || contains_waiting_keyword_ja(masked, WAITING_ACTION_JA)
        || contains_waiting_keyword_ja(masked, WAITING_DECISION_JA)
    {
        return true;
    }
    WAITING_COMMAND_EN.iter().any(|kw| lower.contains(kw))
        || WAITING_VERIFY_EN.iter().any(|kw| lower.contains(kw))
        || WAITING_ACTION_EN.iter().any(|kw| lower.contains(kw))
        || WAITING_DECISION_EN.iter().any(|kw| lower.contains(kw))
}

fn is_negated_waiting_status(line: &str, lower: &str) -> bool {
    const NEGATIONS_JA: &[&str] = &[
        "待ちはありません",
        "待ちはなし",
        "待ちなし",
        "待ち: なし",
        "待ち：なし",
        "待ち:なし",
        "待ち： なし",
        "待ち: 0",
        "待ち：0",
        "待ち:0",
        "待ち： 0",
        "待ちゼロ",
        "待ち0件",
        "待ち 0件",
        "待ちを解消",
        "待ちが解消",
        "待ちは解消",
        "待ちは残っていません",
        "待ちはありませんでした",
    ];
    if NEGATIONS_JA.iter().any(|kw| line.contains(kw)) {
        return true;
    }
    lower.contains("no pending")
        || lower.contains("not waiting")
        || lower.contains("no waiting")
        || lower.contains("0 pending")
        || lower.contains("nothing waiting")
}

/// 1 行を文単位に分割し、定型クロージング文を取り除いて返す。
fn extract_non_closing_sentences(line: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        // 閉じた引用・インラインコード内の句点や疑問符で文を分断しない。
        if let Some(end) = find_matching_quote_end(&chars, i) {
            for &qch in &chars[i..=end] {
                current.push(qch);
            }
            i = end + 1;
            continue;
        }
        let ch = chars[i];
        current.push(ch);
        let is_sentence_end = match ch {
            '。' | '！' | '？' => true,
            '!' | '?' => {
                // URL クエリ `?foo=` の途中を切らないよう、末尾または空白・閉じ括弧の直前のみ区切る。
                chars.get(i + 1).is_none_or(|next| {
                    next.is_whitespace() || matches!(next, ')' | '）' | '"' | '\'' | '」' | '』')
                })
            }
            '.' => {
                // 英語の文末ピリオドのみ区切る（ファイル名やバージョン番号の `.` を避けるため次が空白または末尾）。
                chars.get(i + 1).is_none_or(|next| next.is_whitespace())
                    && !current
                        .trim_end_matches('.')
                        .ends_with(|c: char| c.is_ascii_digit())
            }
            _ => false,
        };
        if is_sentence_end {
            let trimmed = current.trim();
            if !trimmed.is_empty() && !is_boilerplate_closing(&mask_quoted_and_inline_code(trimmed))
            {
                results.push(trimmed.to_owned());
            }
            current.clear();
        }
        i += 1;
    }
    let tail = current.trim();
    if !tail.is_empty() && !is_boilerplate_closing(&mask_quoted_and_inline_code(tail)) {
        results.push(tail.to_owned());
    }
    results
}

/// 定型クロージング（条件付き社交辞令）かどうかを判定する。
fn is_boilerplate_closing(sentence: &str) -> bool {
    let lower = sentence.to_ascii_lowercase();

    // 日本語の直接定型クロージング
    const DIRECT_CLOSINGS_JA: &[&str] = &[
        "お気軽にお申し付けください",
        "お気軽にお知らせください",
        "お気軽にご連絡ください",
        "お気軽にお尋ねください",
        "お気軽にどうぞ",
        "遠慮なくお知らせください",
        "遠慮なくお申し付けください",
        "いつでもお知らせください",
        "いつでもお申し付けください",
        "いつでもご連絡ください",
    ];
    if DIRECT_CLOSINGS_JA.iter().any(|kw| sentence.contains(kw)) {
        return true;
    }

    // 日本語の条件付き社交辞令:
    // (もし|何か|他に|ご不明な?点|気になる点|問題|追加|必要)(が|など)?(あれば|ありましたら|ございましたら|なら|場合).*(お知らせ|教えて|お申し付け|ご連絡)
    const COND_TOPICS_JA: &[&str] = &[
        "もし",
        "何か",
        "なにか",
        "他に",
        "ほかに",
        "その他",
        "ご不明な点",
        "ご不明点",
        "不明点",
        "気になる点",
        "疑問点",
        "問題",
        "追加",
        "必要",
        "ご希望",
        "ご要望",
    ];
    const COND_FORMS_JA: &[&str] = &[
        "あれば",
        "ありましたら",
        "ございましたら",
        "ある場合",
        "でしたら",
        "であれば",
        "なら",
        "場合",
    ];
    const CLOSING_ACTIONS_JA: &[&str] = &[
        "お知らせ",
        "教えて",
        "お申し付け",
        "ご連絡",
        "お声がけ",
        "お伝え",
        "聞いて",
        "ご相談",
    ];

    if let Some(topic_pos) = COND_TOPICS_JA
        .iter()
        .filter_map(|kw| sentence.find(kw))
        .min()
    {
        let after_topic = &sentence[topic_pos..];
        if let Some(cond_pos) = COND_FORMS_JA
            .iter()
            .filter_map(|kw| after_topic.find(kw))
            .min()
        {
            let after_cond = &after_topic[cond_pos..];
            if CLOSING_ACTIONS_JA.iter().any(|kw| after_cond.contains(kw)) {
                return true;
            }
        }
    }

    // 英語の定型クロージング
    const DIRECT_CLOSINGS_EN: &[&str] = &[
        "feel free to ask",
        "feel free to reach out",
        "feel free to let me know",
        "don't hesitate to ask",
        "do not hesitate to ask",
        "happy to help if",
    ];
    if DIRECT_CLOSINGS_EN.iter().any(|kw| lower.contains(kw)) {
        return true;
    }

    if (lower.contains("let me know if") || lower.contains("if you have any"))
        && (lower.contains("any question")
            || lower.contains("anything else")
            || lower.contains("need anything")
            || lower.contains("need further")
            || lower.contains("any issue")
            || lower.contains("any problem")
            || lower.contains("any concern")
            || lower.contains("any feedback")
            || lower.contains("would like me to"))
    {
        return true;
    }

    false
}

/// 完了報告・修正報告のみの文（過去形・完了形・体言止め報告）かどうかを判定する。
fn is_completion_report_only(sentence: &str) -> bool {
    let masked = mask_quoted_and_inline_code(sentence);
    let trimmed = masked.trim().trim_end_matches(['。', '.', '!', '！']);
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    // 疑問符・依頼語尾・有効な待機ステータスを含む文は完了報告のみではない。
    if trimmed.ends_with('?')
        || trimmed.ends_with('？')
        || has_request_ending_ja(trimmed)
        || lower.contains("please ")
        || lower.contains("could you ")
        || lower.contains("can you ")
        || has_explicit_waiting_status_masked(trimmed)
    {
        return false;
    }

    const COMPLETION_ENDINGS_JA: &[&str] = &[
        "しました",
        "済みです",
        "完了です",
        "終わりました",
        "通りました",
        "通過しました",
        "成功しました",
        "確認できました",
        "解決しました",
        "解消しました",
        "ありませんでした",
        "いませんでした",
        "でした",
        "修正",
        "追加",
        "実装",
        "解消",
        "解決",
        "対応",
        "改善",
        "維持",
        "保護",
        "防止",
        "分離",
        "伝達",
        "禁止",
        "更新",
        "削除",
        "完了",
        "済み",
        "折りたたみ",
        "確認済み",
        "通過済み",
        "実装済み",
        "修正済み",
        "対応済み",
        "整理済み",
        "調整",
        "撤廃",
    ];
    if COMPLETION_ENDINGS_JA
        .iter()
        .any(|ending| trimmed.ends_with(ending))
    {
        return true;
    }

    const COMPLETION_PREFIXES_EN: &[&str] = &[
        "i have completed",
        "i've completed",
        "i completed",
        "i have verified",
        "i've verified",
        "i verified",
        "i have run",
        "i've run",
        "i ran ",
        "i have updated",
        "i've updated",
        "i updated",
        "all tests passed",
        "done",
    ];
    COMPLETION_PREFIXES_EN
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn is_command_execution_request(sentence: &str, is_waiting_line: bool) -> bool {
    let masked = mask_quoted_and_inline_code(sentence);
    let lower = masked.to_ascii_lowercase();
    if is_waiting_line
        && !is_negated_waiting_status(&masked, &lower)
        && (contains_waiting_keyword_ja(&masked, WAITING_COMMAND_JA)
            || WAITING_COMMAND_EN.iter().any(|kw| lower.contains(kw)))
    {
        return true;
    }

    const JA_PATTERNS: &[&str] = &[
        "実行してください",
        "実行をお願い",
        "実行お願い",
        "実行してみて",
        "実行して確認",
        "実行していただ",
        "実行してほしい",
        "実行願います",
        "起動してください",
        "起動をお願い",
        "起動お願い",
        "起動してみて",
        "起動して確認",
        "起動していただ",
        "起動してほしい",
        "走らせて",
        "回してください",
        "叩いてください",
        "コマンドを実行",
        "コマンドを打って",
        "コマンドを試して",
    ];
    if JA_PATTERNS.iter().any(|kw| masked.contains(kw)) {
        return true;
    }

    if masked.contains("コマンド") && has_request_ending_ja(&masked) {
        return true;
    }

    // 「ローカルで」「端末で」「ターミナルで」は、実行・起動系語句または同一文内インラインコマンドを伴う場合のみ該当。
    const LOCAL_ENV_HINTS: &[&str] = &["ローカルで", "端末で", "ターミナルで"];
    const EXEC_ACTION_HINTS: &[&str] = &[
        "実行",
        "起動",
        "コマンド",
        "叩",
        "打って",
        "走らせ",
        "回して",
        "試して",
    ];
    if LOCAL_ENV_HINTS.iter().any(|kw| masked.contains(kw))
        && has_request_ending_ja(&masked)
        && (EXEC_ACTION_HINTS.iter().any(|kw| masked.contains(kw))
            || !extract_inline_commands(sentence).is_empty())
    {
        return true;
    }

    const EN_PATTERNS: &[&str] = &[
        "please run",
        "run the following",
        "run this command",
        "execute the following",
        "execute this command",
        "please execute",
        "please start",
        "please launch",
        "try running",
        "run locally",
    ];
    EN_PATTERNS.iter().any(|kw| lower.contains(kw))
}

fn is_verification_request(sentence: &str, is_waiting_line: bool) -> bool {
    let masked = mask_quoted_and_inline_code(sentence);
    let lower = masked.to_ascii_lowercase();
    let negated_waiting = is_negated_waiting_status(&masked, &lower);
    if is_waiting_line && !negated_waiting {
        if contains_waiting_keyword_ja(&masked, WAITING_VERIFY_JA)
            || WAITING_VERIFY_EN.iter().any(|kw| lower.contains(kw))
        {
            return true;
        }
        if lower.contains("verification") || lower.contains("confirmation") {
            return true;
        }
    }

    const VERIFY_TARGETS_JA: &[&str] = &[
        "実機確認",
        "実機で確認",
        "動作確認",
        "動作を確認",
        "挙動確認",
        "挙動を確認",
        "画面確認",
        "画面を確認",
        "画面表示を確認",
        "表示確認",
        "表示を確認",
        "目視確認",
        "目視で確認",
        "見た目を確認",
        "ブラウザで確認",
        "実画面で確認",
        "uiを確認",
        "ui を確認",
    ];
    if VERIFY_TARGETS_JA
        .iter()
        .any(|kw| lower.contains(kw) || masked.contains(kw))
        && has_request_ending_ja(&masked)
    {
        return true;
    }

    const VERIFY_EN: &[&str] = &[
        "please verify",
        "verify on your",
        "verify in your",
        "check on your device",
        "check the ui",
        "test on your device",
        "manual verification",
        "please check the display",
        "please confirm the behavior",
        "awaiting your verification",
        "waiting for your verification",
    ];
    VERIFY_EN.iter().any(|kw| lower.contains(kw))
}

fn is_user_action_request(sentence: &str, is_waiting_line: bool) -> bool {
    let masked = mask_quoted_and_inline_code(sentence);
    let lower = masked.to_ascii_lowercase();
    let negated_waiting = is_negated_waiting_status(&masked, &lower);
    if is_waiting_line && !negated_waiting {
        if contains_waiting_keyword_ja(&masked, WAITING_ACTION_JA)
            || contains_your_waiting_ja(&masked)
        {
            return true;
        }
        // approval / decision 待ちは DecisionOrQuestion に譲る。
        let is_decision_waiting_en =
            lower.contains("approval") || lower.contains("decision") || lower.contains("answer");
        if !is_decision_waiting_en && WAITING_ACTION_EN.iter().any(|kw| lower.contains(kw)) {
            return true;
        }
    }

    const ACTION_VERBS_JA: &[&str] = &[
        "設定",
        "操作",
        "建築",
        "配置",
        "ログイン",
        "サインイン",
        "認証",
        "入力",
        "切り替え",
        "切替",
        "クリック",
        "押下",
        "押して",
        "再起動",
        "リロード",
        "インストール",
        "コピー",
        "貼り付け",
        "ペースト",
        "アップロード",
        "ダウンロード",
        "登録",
        "有効化",
        "無効化",
        "開いて",
        "実施",
        "作業",
        "手順",
        "用意",
        "準備",
        "対応",
        "更新",
        "編集",
        "修正",
        "追加",
        "変更",
        "削除",
        "共有",
        "提供",
    ];
    if ACTION_VERBS_JA.iter().any(|kw| masked.contains(kw)) && has_request_ending_ja(&masked) {
        return true;
    }

    const ACTION_EN: &[&str] = &[
        "please configure",
        "please set up",
        "please setup",
        "please log in",
        "please login",
        "please sign in",
        "please enter",
        "please input",
        "please switch",
        "please click",
        "please restart",
        "please reload",
        "please install",
        "please enable",
        "please disable",
        "please update",
        "please open",
        "please provide",
        "please share",
        "please complete",
        "please perform",
        "follow these steps",
        "action required",
    ];
    ACTION_EN.iter().any(|kw| lower.contains(kw))
}

fn is_decision_or_question(sentence: &str, is_waiting_line: bool) -> bool {
    let masked = mask_quoted_and_inline_code(sentence);
    let lower = masked.to_ascii_lowercase();
    if is_waiting_line
        && !is_negated_waiting_status(&masked, &lower)
        && (contains_waiting_keyword_ja(&masked, WAITING_DECISION_JA)
            || WAITING_DECISION_EN.iter().any(|kw| lower.contains(kw)))
    {
        return true;
    }

    let trimmed_end = masked
        .trim()
        .trim_end_matches(['"', '\'', '」', '』', ')', '）']);
    if trimmed_end.ends_with('?') || trimmed_end.ends_with('？') {
        return true;
    }

    const QUESTION_JA: &[&str] = &[
        "進めてよいですか",
        "進めてよろしいですか",
        "進めてよろしいでしょうか",
        "進めてもよいですか",
        "進めてもよろしいでしょうか",
        "進めていいですか",
        "よろしいでしょうか",
        "よろしいですか",
        "問題ないでしょうか",
        "問題ありませんか",
        "大丈夫でしょうか",
        "どちらにしますか",
        "どちらがよいですか",
        "どちらが良いですか",
        "どれにしますか",
        "いかがでしょう",
        "どうしますか",
        "どうしましょうか",
        "許可をお願い",
        "許可お願い",
        "ご承認をお願い",
        "承認をお願い",
        "ご判断をお願い",
        "判断をお願い",
        "ご指示をお願い",
        "教えてください",
        "お知らせください",
        "ご回答ください",
        "回答をお願い",
        "回答お願い",
        "選んでください",
        "選択してください",
        "指定してください",
    ];
    if QUESTION_JA.iter().any(|kw| masked.contains(kw)) {
        return true;
    }

    const QUESTION_EN: &[&str] = &[
        "should i proceed",
        "shall i proceed",
        "would you like me to",
        "do you want me to",
        "which option",
        "which approach",
        "which one do you prefer",
        "please confirm if",
        "please let me know which",
        "please advise",
        "could you clarify",
        "can you confirm",
        "need your approval",
    ];
    QUESTION_EN.iter().any(|kw| lower.contains(kw))
}

fn has_request_ending_ja(sentence: &str) -> bool {
    const ENDINGS: &[&str] = &[
        "してください",
        "をお願い",
        "お願いします",
        "お願いいたし",
        "お願いでき",
        "してみて",
        "していただ",
        "してほしい",
        "ください",
        "願います",
        "いただけますか",
        "いただけますでしょうか",
        "もらえますか",
        "行ってください",
    ];
    ENDINGS.iter().any(|kw| sentence.contains(kw))
}

fn build_title(category: AssistantRequestCategory, body: &str) -> String {
    let prefix = category.title_prefix();
    let normalized = normalize_one_line(body);
    let combined = format!("{prefix}{normalized}");
    truncate_chars(&combined, TITLE_MAX_CHARS)
}

struct MarkdownBlock {
    start: usize,
    fenced: bool,
}

fn build_description(content: &str, trigger: &ProseLine, command_hint: Option<&str>) -> String {
    let mut lines: Vec<_> = content.lines().collect();
    let mut blocks = Vec::new();
    let mut fence = None;
    let mut in_prose = false;
    for (start, line) in lines.iter().enumerate() {
        let text = line.trim_start();
        if let Some((ch, len)) = fence {
            if is_closing_fence(text, ch, len) {
                fence = None;
            }
        } else if let Some((ch, len, _)) = detect_opening_fence(text) {
            blocks.push(MarkdownBlock {
                start,
                fenced: true,
            });
            fence = Some((ch, len));
            in_prose = false;
        } else if text.is_empty() {
            in_prose = false;
        } else if !in_prose {
            blocks.push(MarkdownBlock {
                start,
                fenced: false,
            });
            in_prose = true;
        }
    }
    let closing;
    if let Some((ch, len)) = fence {
        closing = ch.to_string().repeat(len);
        lines.push(&closing);
    }

    let mut prefix = String::new();
    loop {
        let limit = DESCRIPTION_MAX_CHARS - prefix.chars().count();
        let (start, body) = markdown_tail(&lines, &blocks, limit);
        if trigger.has_waiting_status && trigger.raw_line_idx < start && prefix.is_empty() {
            let status = truncate_chars(lines[trigger.raw_line_idx], DESCRIPTION_MAX_CHARS / 2);
            prefix = format!("{status}\n\n…\n\n");
        } else if let Some(cmd) = command_hint
            && !body.contains(cmd)
            && !prefix.contains(cmd)
            && cmd.chars().count() + 16 < limit
        {
            let hint = if cmd.contains('`') {
                format!("```sh\n{cmd}\n```")
            } else {
                format!("`{cmd}`")
            };
            prefix.push_str(&format!("{hint}\n\n…\n\n"));
        } else {
            return prefix + &body;
        }
    }
}

fn markdown_tail(lines: &[&str], blocks: &[MarkdownBlock], limit: usize) -> (usize, String) {
    let mut start = lines.len();
    let mut remaining = limit;
    for block in blocks.iter().rev() {
        let size = lines[block.start..start]
            .iter()
            .map(|line| line.chars().count() + 1)
            .sum::<usize>()
            - usize::from(start == lines.len());
        if size > remaining {
            break;
        }
        remaining -= size;
        start = block.start;
    }
    if start < lines.len() {
        return (start, lines[start..].join("\n"));
    }

    // 末尾ブロックだけでも収まらない場合は、フェンスの内側で行単位に切る。
    let last = blocks.last().unwrap();
    let mut end = lines.len();
    let mut budget = limit - 2;
    if last.fenced {
        end -= 1;
        let overhead = lines[last.start].chars().count() + lines[end].chars().count() + 2;
        if overhead >= budget || end == last.start + 1 {
            return (last.start, "…".to_owned());
        }
        budget -= overhead;
    }
    start = end;
    while start > last.start + usize::from(last.fenced) {
        let size = lines[start - 1].chars().count() + usize::from(start < end);
        if size > budget {
            break;
        }
        budget -= size;
        start -= 1;
    }
    let excerpt = if start == end {
        start -= 1;
        let mut tail = tail_chars(lines[start], budget + 1);
        if !last.fenced && tail.matches('`').count() % 2 == 1 {
            tail = tail.replacen('`', "", 1);
        }
        format!("…{tail}")
    } else {
        format!("…\n{}", lines[start..end].join("\n"))
    };
    if last.fenced {
        (
            start,
            format!("{}\n{excerpt}\n{}", lines[last.start], lines[end]),
        )
    } else {
        (start, excerpt)
    }
}

fn normalize_one_line(text: &str) -> String {
    let stripped_bullet = text
        .trim()
        .trim_start_matches(['-', '*', '・', '|', ' '])
        .trim_end_matches('|')
        .trim();
    let mut out = String::with_capacity(stripped_bullet.len());
    let mut prev_ws = false;
    for ch in stripped_bullet.chars() {
        if matches!(ch, '`' | '*') {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out.trim().to_owned()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(count - max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 選択要求の連続リストだけを抽出する() {
        for body in [
            "どちらにしますか？\n\n- 案1\n- 案2",
            "- 案1\n- 案2\n  \nどの方式にしますか？",
        ] {
            assert_eq!(
                detect_assistant_request(body).unwrap().options.len(),
                2,
                "{body}"
            );
        }
        let request =
            detect_assistant_request("1. 甲: 早い\n2. 乙 — 安い\nどちらにしますか？").unwrap();
        assert_eq!(request.options.len(), 2);
        assert_eq!(request.options[1].description.as_deref(), Some("安い"));
        for body in [
            "- 案1\n- 案2\n別件の説明です。\nどちらにしますか？",
            "どちらにしますか？\n別件の説明です。\n- 案1\n- 案2",
            "- 案1\n- 案2\nこの方針で進めてよいですか？",
            "- 案1\n- 案2\nどの部分を確認しますか？",
            "どちらにしますか？\n## 別件\n- 案1\n- 案2",
            "- 案1\n- 案2\n~~~\n~~~\nどちらにしますか？",
            "どれにしますか？\n- 甲\n- 乙\n- 丙\n- 丁\n- 戊\n- 己\n- 庚",
            "どれにしますか？\n> - 甲\n> - 乙",
            "どれにしますか？\n- 甲 | A\n- 乙 | B",
            &format!("どれにしますか？\n- 甲\n- {}", "長".repeat(81)),
            &format!("どれにしますか？\n- 甲\n- 乙：{}", "長".repeat(199)),
            "- 甲\n- 乙\n進めてよいですか？",
            "どちらにしますか？\n- 甲\n- cargo test",
            "どれにしますか？\n~~~\n- 甲\n- 乙\n~~~",
            "どれにしますか？\n- 甲\n- 修正しました。",
            "どれにしますか？\n- 甲\n1. 乙",
        ] {
            assert!(
                detect_assistant_request(body).is_none_or(|r| r.options.is_empty()),
                "{body}"
            );
        }
    }

    #[test]
    fn detects_command_execution_with_fenced_block_and_inline_command() {
        let fenced = "ビルド準備が完了しました。\nローカルで以下のコマンドを実行してください。\n```bash\n./gradlew runClient\n```";
        let res = detect_assistant_request(fenced).expect("should detect command execution");
        assert_eq!(res.category, AssistantRequestCategory::CommandExecution);
        assert!(res.title.starts_with("コマンド実行依頼: "));
        assert!(res.title.contains("./gradlew runClient"));
        assert!(res.title.chars().count() <= TITLE_MAX_CHARS);
        assert!(res.description.chars().count() <= DESCRIPTION_MAX_CHARS);

        let inline = "動作確認のため `cargo test -p nexumd` を実行してください。";
        let res_inline = detect_assistant_request(inline).expect("should detect inline command");
        assert_eq!(
            res_inline.category,
            AssistantRequestCategory::CommandExecution
        );
        assert!(res_inline.title.contains("cargo test -p nexumd"));

        let english =
            "Please run the following command locally:\n```sh\npnpm --dir apps/web dev\n```";
        let res_en = detect_assistant_request(english).expect("should detect English command");
        assert_eq!(res_en.category, AssistantRequestCategory::CommandExecution);
    }

    #[test]
    fn picks_actual_command_over_cd_in_multiline_shell_fence() {
        let multiline = "以下のコマンドを実行してください。\n```bash\ncd apps/web\npnpm dev\n```";
        let res = detect_assistant_request(multiline).expect("should detect command");
        assert_eq!(res.category, AssistantRequestCategory::CommandExecution);
        assert!(res.title.contains("pnpm dev"));
        assert!(!res.title.contains("cd apps/web"));
    }

    #[test]
    fn ignores_non_shell_code_fence_and_classifies_local_verification_correctly() {
        let rust_and_verify = "型定義を更新しました。\n```rust\npub struct Foo {\n    pub bar: usize,\n}\n```\nローカルで動作確認をお願いします。";
        let res = detect_assistant_request(rust_and_verify)
            .expect("should detect verification instead of command");
        assert_eq!(res.category, AssistantRequestCategory::Verification);
        assert!(res.title.starts_with("動作確認依頼: "));
        assert!(!res.title.contains("pub struct Foo"));
    }

    #[test]
    fn detects_verification_requests_and_waiting_status_tables() {
        let ja = "修正を反映しました。実機確認をお願いします。";
        let res = detect_assistant_request(ja).expect("should detect verification");
        assert_eq!(res.category, AssistantRequestCategory::Verification);
        assert!(res.title.starts_with("動作確認依頼: "));

        // 助詞省略「お願いします」
        let ja_no_particle = "修正しました。実機確認お願いします。";
        let res_np = detect_assistant_request(ja_no_particle)
            .expect("should detect particle-omitted request");
        assert_eq!(res_np.category, AssistantRequestCategory::Verification);

        let table = "| 項目 | 状態 |\n| --- | --- |\n| ログイン画面 | 実機確認待ち |\n\n上記の通り進捗をまとめました。";
        let res_table = detect_assistant_request(table).expect("should detect waiting table");
        assert_eq!(res_table.category, AssistantRequestCategory::Verification);

        let en = "The layout fix is deployed. Please verify on your device.";
        let res_en = detect_assistant_request(en).expect("should detect English verification");
        assert_eq!(res_en.category, AssistantRequestCategory::Verification);
    }

    #[test]
    fn detects_user_action_and_all_waiting_status_variants() {
        let ja = "OAuth アプリの作成後、管理画面からログインして API キーを設定してください。";
        let res = detect_assistant_request(ja).expect("should detect user action");
        assert_eq!(res.category, AssistantRequestCategory::UserAction);
        assert!(res.title.starts_with("作業依頼: "));

        let en = "Please switch to the staging profile and restart the client.";
        let res_en = detect_assistant_request(en).expect("should detect English action");
        assert_eq!(res_en.category, AssistantRequestCategory::UserAction);

        // 上流・下流同期された待機ステータス群（UserAction）
        for case in [
            "| 拠点 | あなたの建築待ち |",
            "- あなたの操作待ち",
            "- 入力待ち",
            "- 設定待ち",
            "- 対応待ち",
            "Waiting for your build before continuing.",
            "Awaiting user action on the external console.",
            "Pending user input for credentials.",
        ] {
            let detected = detect_assistant_request(case)
                .unwrap_or_else(|| panic!("should detect UserAction for: {case}"));
            assert_eq!(
                detected.category,
                AssistantRequestCategory::UserAction,
                "expected UserAction for: {case}"
            );
        }

        // 上流・下流同期された待機ステータス群（DecisionOrQuestion）
        for case in [
            "- 返答待ち",
            "- 指示待ち",
            "Awaiting your approval to merge.",
            "Waiting for your decision on the rollout.",
        ] {
            let detected = detect_assistant_request(case)
                .unwrap_or_else(|| panic!("should detect DecisionOrQuestion for: {case}"));
            assert_eq!(
                detected.category,
                AssistantRequestCategory::DecisionOrQuestion,
                "expected DecisionOrQuestion for: {case}"
            );
        }
    }

    #[test]
    fn preserves_earlier_waiting_status_line_in_description() {
        let mut lines = vec!["| 拠点 | あなたの建築待ち |".to_owned()];
        for i in 1..=10 {
            lines.push(format!("ステップ {i} の処理と検証を完了しました。"));
        }
        let text = lines.join("\n");
        let res = detect_assistant_request(&text).expect("should detect earlier waiting line");
        assert_eq!(res.category, AssistantRequestCategory::UserAction);
        assert!(
            res.description.contains("あなたの建築待ち"),
            "description must retain trigger waiting line: {}",
            res.description
        );
    }

    #[test]
    fn detects_decision_or_question() {
        let ja = "方式 A と方式 B のどちらにしますか？";
        let res = detect_assistant_request(ja).expect("should detect question");
        assert_eq!(res.category, AssistantRequestCategory::DecisionOrQuestion);
        assert!(res.title.starts_with("確認・質問: "));

        let ja_proceed = "この設計で進めてよろしいでしょうか。";
        let res_p = detect_assistant_request(ja_proceed).expect("should detect proceed check");
        assert_eq!(res_p.category, AssistantRequestCategory::DecisionOrQuestion);

        let en = "Should I proceed with option A or option B?";
        let res_en = detect_assistant_request(en).expect("should detect English question");
        assert_eq!(
            res_en.category,
            AssistantRequestCategory::DecisionOrQuestion
        );
    }

    #[test]
    fn ignores_boilerplate_closings_completion_reports_and_negated_waiting() {
        let negatives = [
            "完了しました。他にあればお知らせください。",
            "修正とテストが完了しました。何かあればお知らせください。",
            "対応済みです。ご不明点があればお知らせください。",
            "問題があればお知らせください。",
            "必要であれば教えてください。",
            "お気軽にお申し付けください。",
            "All tests passed. Let me know if you have any questions.",
            "Done. Feel free to ask if you need anything else.",
            "テストを実行しました。動作確認しました。すべて成功しました。",
            "確認待ち: なし",
            "実機確認待ち: なし",
            "実機確認待ちはありません。",
            "動作確認待ち: 0",
            "実機確認待ちは残っていません。",
            "実機確認待ちを解消しました。",
        ];
        for text in negatives {
            assert_eq!(
                detect_assistant_request(text),
                None,
                "must NOT trigger for boilerplate/completion/negated waiting: {text}"
            );
        }
    }

    #[test]
    fn ignores_code_fence_comments_quotes_and_rhetorical_headings() {
        let code_comment = "処理を更新しました。\n```bash\n# 実機確認をお願いします。以下のコマンドを実行してください？\n# cargo test\n```\n以上で作業完了です。";
        assert_eq!(detect_assistant_request(code_comment), None);

        let quoted = "> 実機確認をお願いします。以下のコマンドを実行してください？\n\n上記コメントへの対応を完了しました。";
        assert_eq!(detect_assistant_request(quoted), None);

        let heading_question =
            "## なぜこの問題が発生するか？\n原因はキャッシュ不整合でした。\n修正を完了しました。";
        assert_eq!(detect_assistant_request(heading_question), None);
    }

    #[test]
    fn ignores_old_middle_paragraph_outside_tail_window() {
        let mut lines = vec!["以前は以下のコマンドを実行してくださいと案内しました。".to_owned()];
        for i in 1..=10 {
            lines.push(format!("ステップ {i} の処理と検証を完了しました。"));
        }
        let text = lines.join("\n");
        assert_eq!(detect_assistant_request(&text), None);
    }

    #[test]
    fn respects_title_description_and_multibyte_single_line_tail_limits() {
        let long_req = format!("{}を設定してください。", "とても長い設定項目名".repeat(30));
        let res = detect_assistant_request(&long_req).expect("should detect long request");
        assert!(res.title.chars().count() <= TITLE_MAX_CHARS);
        assert!(res.description.chars().count() <= DESCRIPTION_MAX_CHARS);
        assert!(res.title.ends_with('…'));

        // 日本語マルチバイト 1,600 文字超の単一行（tail_chars UTF-8 境界安全確認）
        let huge_ja_single_line = format!(
            "{}最後に実機確認をお願いします。",
            "あいうえおかきくけこ".repeat(200)
        );
        let res_huge = detect_assistant_request(&huge_ja_single_line)
            .expect("should detect tail of huge line");
        assert_eq!(res_huge.category, AssistantRequestCategory::Verification);
        assert!(res_huge.title.chars().count() <= TITLE_MAX_CHARS);
        assert!(res_huge.description.chars().count() <= DESCRIPTION_MAX_CHARS);
    }

    #[test]
    fn ignores_release_summary_quoted_labels_and_waiting_modifiers() {
        let v1_11_summary = "\
## v1.11 修正サマリ

### ツール・承認表示の修正
- 未完了ツール・質問待機の誤「成功」表示解消（#323, #324）: 完了イベント未達の ask_question 等が偽の「成功 (ok)」にならず「回答待ち / 未完了」として表示されるよう修正。
- 承認待ちの不具合を修正しました。
- ツール承認待ちで偽完了しないよう改善。
- 確認待ち表示のトーンを調整。

### 入力・タイムアウト・カード表示
- 入力待ちのタイムアウトを撤廃。
- `approval_pending`（承認待ち）の遷移条件を修正しました。
- 完了済みツール・思考カードのデフォルト折りたたみ。";

        assert_eq!(
            detect_assistant_request(v1_11_summary),
            None,
            "must NOT trigger for v1.11 fix summary"
        );

        let negatives = [
            "承認待ちの不具合を修正しました。",
            "ツール承認待ちで偽完了しないよう改善。",
            "確認待ち表示のトーンを調整。",
            "入力待ちのタイムアウトを撤廃。",
            "`approval_pending`（承認待ち）の遷移条件を修正しました。",
            "「進めてよいですか？」という確認文言を更新しました。",
            "完了済みツール・思考カードのデフォルト折りたたみ。",
            "確認待ち状態のカードを整理済み。",
            "\"Waiting for your approval\" ラベルの文言を更新しました。",
        ];
        for text in negatives {
            assert_eq!(
                detect_assistant_request(text),
                None,
                "must NOT trigger for fix report or quoted/modified waiting text: {text}"
            );
        }
    }

    #[test]
    fn detects_valid_waiting_predicates_and_quoted_target_requests() {
        let verif_desu = detect_assistant_request("現在は実機確認待ちです。")
            .expect("should detect waiting predicate です");
        assert_eq!(verif_desu.category, AssistantRequestCategory::Verification);

        let verif_natteimasu = detect_assistant_request("ビルドはユーザー確認待ちとなっています。")
            .expect("should detect waiting predicate となっています");
        assert_eq!(
            verif_natteimasu.category,
            AssistantRequestCategory::Verification
        );

        let quoted_action = detect_assistant_request("「設定」画面を開いて変更してください。")
            .expect("should detect request with quoted label");
        assert_eq!(quoted_action.category, AssistantRequestCategory::UserAction);
        assert!(quoted_action.title.contains("「設定」画面"));

        let approval_q = detect_assistant_request("承認待ちです。進めてよいかお知らせください。")
            .expect("should detect approval waiting and question");
        assert_eq!(
            approval_q.category,
            AssistantRequestCategory::DecisionOrQuestion
        );

        // 単一引用符（英語アポストロフィ）や未閉鎖引用を壊さないことを確認
        assert_eq!(
            mask_quoted_and_inline_code("Don't skip `cmd` or 「ラベル」"),
            "Don't skip   or  "
        );
        assert_eq!(
            mask_quoted_and_inline_code("未閉鎖の「確認をお願いします。"),
            "未閉鎖の「確認をお願いします。"
        );
    }
}
