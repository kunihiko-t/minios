//! user shell（`SH.ELF`）の行の組み立てと、字句・構文の解析。
//!
//! syscallを呼ばない部分だけをここへ置く。shellのbinが`mod syntax`として
//! 使い、`minios_guest`のlibはtest buildだけでこのfileを読み込んでhost上で
//! 検査する（kernelの`shell`と同じ形）。このためここは`core`と`minios_abi`
//! だけに依存する。

use minios_abi::syscall::{MAX_PATH_LEN, MAX_PROCESSES, SPAWN_MAX_ARGC};

/// 1行の上限。超えた行はerrorを出して捨てる。
pub const LINE_MAX: usize = 256;
/// pipelineの段数上限。shellと合わせてkernelの`MAX_PROCESSES`に収まる。
pub const MAX_STAGES: usize = MAX_PROCESSES - 1;
// errorの文言は段数とprocess数を数字で書くため、上限が変わったら直す。
const _: () = assert!(MAX_STAGES == 7);

/// `LINE_MAX`を超えた行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineTooLong;

/// stdinのbyte列から1行ずつを組み立てる。
///
/// 改行までのbyteを`LINE_MAX`個まで溜め、超えた行は改行かEOFで
/// `LineTooLong`として捨てる。改行のない最終行もEOFで1行として返す。
pub struct LineBuffer {
    bytes: [u8; LINE_MAX],
    len: usize,
    overflow: bool,
}

impl LineBuffer {
    pub const fn new() -> Self {
        Self {
            bytes: [0; LINE_MAX],
            len: 0,
            overflow: false,
        }
    }

    /// 次の行のbyteをまだ1個も受け取っていないか。対話shellはこの間だけ
    /// promptを出す。上限を超えた行も`len`は`LINE_MAX`のまま残る。
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 1 byteを足す。改行で行が終わったら、改行を除いた行か`LineTooLong`を
    /// 返す。
    pub fn push(&mut self, byte: u8) -> Option<Result<&[u8], LineTooLong>> {
        if byte == b'\n' {
            return Some(self.take());
        }
        if self.len == LINE_MAX {
            self.overflow = true;
        } else {
            self.bytes[self.len] = byte;
            self.len += 1;
        }
        None
    }

    /// stdinのEOFで、改行のない最終行を返す。溜めたbyteが無ければ`None`。
    pub fn finish(&mut self) -> Option<Result<&[u8], LineTooLong>> {
        if self.is_empty() {
            return None;
        }
        Some(self.take())
    }

    fn take(&mut self) -> Result<&[u8], LineTooLong> {
        let len = core::mem::take(&mut self.len);
        if core::mem::take(&mut self.overflow) {
            return Err(LineTooLong);
        }
        Ok(&self.bytes[..len])
    }
}

/// 1個のcommand。`argv[0]`がcommand名である。
#[derive(Clone, Copy)]
pub struct Stage<'a> {
    pub argv: [&'a [u8]; SPAWN_MAX_ARGC],
    pub argc: usize,
}

pub struct Pipeline<'a> {
    pub stages: [Stage<'a>; MAX_STAGES],
    pub count: usize,
    pub input: Option<&'a [u8]>,
    pub output: Option<&'a [u8]>,
}

/// 字句1個。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token<'a> {
    /// 1文字の演算子`|`、`<`、`>`。
    Op(u8),
    /// 語。引用符で囲んだ語は引用符を除いた中身で、演算子や空白も含められる。
    /// `quoted`は引用符で囲んだ語か。囲んだ`"$?"`は置き換えない。
    Word { text: &'a [u8], quoted: bool },
}

/// 語を区切るbyte。
const fn is_separator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'|' | b'<' | b'>')
}

/// 空白で区切った語と、1文字の演算子`|`、`<`、`>`を順に返す。
///
/// `"…"`か`'…'`で囲んだ部分は1個の語になり、中の空白と演算子は文字として
/// 扱う（`cat "my notes.txt"`）。escapeはなく、引用符は語の全体を囲む必要が
/// ある。閉じていない引用符や、語の途中の引用符は構文errorである。
fn tokens(line: &[u8]) -> impl Iterator<Item = Result<Token<'_>, &'static str>> {
    let mut rest = line;
    core::iter::from_fn(move || {
        while let [b' ' | b'\t' | b'\r', tail @ ..] = rest {
            rest = tail;
        }
        let first = *rest.first()?;
        if matches!(first, b'|' | b'<' | b'>') {
            rest = &rest[1..];
            return Some(Ok(Token::Op(first)));
        }
        if matches!(first, b'"' | b'\'') {
            let body = &rest[1..];
            let Some(close) = body.iter().position(|&byte| byte == first) else {
                rest = &[];
                return Some(Err("unterminated quote"));
            };
            let word = &body[..close];
            rest = &body[close + 1..];
            if rest.first().is_some_and(|&byte| !is_separator(byte)) {
                rest = &[];
                return Some(Err("quotes must enclose a whole word"));
            }
            return Some(Ok(Token::Word {
                text: word,
                quoted: true,
            }));
        }
        let len = rest
            .iter()
            .position(|&byte| is_separator(byte))
            .unwrap_or(rest.len());
        let (word, tail) = rest.split_at(len);
        rest = tail;
        if word.iter().any(|&byte| matches!(byte, b'"' | b'\'')) {
            rest = &[];
            return Some(Err("quotes must enclose a whole word"));
        }
        Some(Ok(Token::Word {
            text: word,
            quoted: false,
        }))
    })
}

/// 引用符で囲まない語を置き換える特殊parameter。
#[derive(Clone, Copy)]
pub struct Params<'a> {
    /// `$?`：直前の終了statusの10進数。
    pub status: &'a [u8],
    /// `$!`：最後にbackgroundで起動したprocessのpid。まだ無ければ`None`で、
    /// 語そのものが消える。
    pub last_background: Option<&'a [u8]>,
    /// `$0`：scriptのpath。stdinを読むshellでは`sh`。
    pub name: &'a [u8],
    /// `$1`から`$9`：scriptへ渡した引数。無い番号の語は消える。
    pub args: &'a [&'a [u8]],
    /// `$#`：`args`の個数の10進数。
    pub count: &'a [u8],
}

impl<'a> Params<'a> {
    /// 引用符で囲まない語`text`が特殊parameterなら、置き換えた結果を返す。
    /// 値の無いparameterは`Some(None)`、parameterでない語は`None`である。
    fn expand(&self, text: &[u8]) -> Option<Option<&'a [u8]>> {
        Some(match text {
            b"$?" => Some(self.status),
            b"$!" => self.last_background,
            b"$#" => Some(self.count),
            b"$0" => Some(self.name),
            &[b'$', digit @ b'1'..=b'9'] => self.args.get(usize::from(digit - b'1')).copied(),
            _ => return None,
        })
    }
}

/// 構文検査だけに使う特殊parameter。実行時の値で検査の結果が変わらない
/// よう、どのparameterにも値を持たせる。
const CHECK_PARAMS: Params<'static> = Params {
    status: b"0",
    last_background: Some(b"0"),
    name: b"sh",
    args: &[b"0", b"0", b"0", b"0", b"0", b"0", b"0", b"0", b"0"],
    count: b"9",
};

/// 1行をpipelineへ分解する。空行は`Ok(None)`。引用符で囲まない語`$?`、
/// `$!`、`$#`、`$0`から`$9`は`params`の値へ置き換える。値の無いparameter
/// の語は消え、redirectのfile名の位置で消えれば`ambiguous redirect`になる。
pub fn parse<'a>(line: &'a [u8], params: Params<'a>) -> Result<Option<Pipeline<'a>>, &'static str> {
    let empty = Stage {
        argv: [&[]; SPAWN_MAX_ARGC],
        argc: 0,
    };
    let mut pipeline = Pipeline {
        stages: [empty; MAX_STAGES],
        count: 1,
        input: None,
        output: None,
    };
    let mut redirect: Option<u8> = None;
    for token in tokens(line) {
        let stage = &mut pipeline.stages[pipeline.count - 1];
        match token? {
            Token::Op(b'|') => {
                if redirect.is_some() || stage.argc == 0 {
                    return Err("syntax error near '|'");
                }
                if pipeline.output.is_some() {
                    return Err("'>' is only allowed on the last command");
                }
                if pipeline.count == MAX_STAGES {
                    return Err("too many commands in a pipeline (max 7)");
                }
                pipeline.count += 1;
            }
            Token::Op(op) => {
                if redirect.is_some() {
                    return Err("syntax error near redirection");
                }
                redirect = Some(op);
            }
            Token::Word { text, quoted } => {
                let expanded = if quoted { None } else { params.expand(text) };
                let word = match expanded {
                    None => text,
                    Some(Some(value)) => value,
                    Some(None) if redirect.is_some() => return Err("ambiguous redirect"),
                    Some(None) => continue,
                };
                match redirect.take() {
                    Some(b'<') => {
                        if pipeline.count != 1 || pipeline.input.is_some() {
                            return Err("'<' is only allowed once on the first command");
                        }
                        pipeline.input = Some(word);
                    }
                    Some(_) => {
                        if pipeline.output.is_some() {
                            return Err("'>' is only allowed once");
                        }
                        pipeline.output = Some(word);
                    }
                    None => {
                        if stage.argc == SPAWN_MAX_ARGC {
                            return Err("too many arguments");
                        }
                        stage.argv[stage.argc] = word;
                        stage.argc += 1;
                    }
                }
            }
        }
    }
    if redirect.is_some() {
        return Err("missing file name after redirection");
    }
    let last = &pipeline.stages[pipeline.count - 1];
    if last.argc == 0 {
        if pipeline.count == 1 && pipeline.input.is_none() && pipeline.output.is_none() {
            return Ok(None);
        }
        return Err("missing command");
    }
    Ok(Some(pipeline))
}

/// command名をpathへ解決する。`/`を含めばそのまま、含まなければ
/// `BIN/NAME.ELF`（大文字）にする。
pub fn resolve<'a>(name: &'a [u8], buffer: &'a mut [u8; MAX_PATH_LEN]) -> &'a [u8] {
    if name.contains(&b'/') {
        return name;
    }
    let mut len = 0;
    // `cd`の後でも見つかるよう、root基準の絶対pathにする。
    for &byte in b"/BIN/".iter().chain(name).chain(b".ELF") {
        if len == MAX_PATH_LEN {
            // kernelが`EINVAL`で拒否する長さのままspawnへ渡す。
            break;
        }
        buffer[len] = byte.to_ascii_uppercase();
        len += 1;
    }
    &buffer[..len]
}

/// `exit [code]`の引数を10進数として読む。
///
/// 負の値は負のまま積み上げるため、`$?`が取りうる`i32::MIN`も読める。
pub fn parse_code(word: &[u8]) -> Option<i32> {
    let (negative, digits) = match word {
        [b'-', rest @ ..] => (true, rest),
        _ => (false, word),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i32 = 0;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        let digit = i32::from(byte - b'0');
        value = value.checked_mul(10)?;
        value = if negative {
            value.checked_sub(digit)?
        } else {
            value.checked_add(digit)?
        };
    }
    Some(value)
}

/// 1行に並べたpipelineの区切り。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connector {
    /// `;`：前の結果に関係なく次を実行する。
    Then,
    /// `&&`：直前の終了statusが0なら次を実行する。
    And,
    /// `||`：直前の終了statusが0以外なら次を実行する。
    Or,
    /// `&`：前のpipelineをbackgroundで起動し、待たずに次を実行する。
    Background,
}

/// 直後の文字を新しい語の先頭にするbyte。空白、tab、演算子の文字である。
fn ends_word(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b';' | b'&' | b'|' | b'<' | b'>')
}

/// `#`から行末までのcommentを除いた部分を返す。`#`がcommentを始めるのは、
/// 引用符の外で語の先頭にある場合（行頭か、空白・tab・`;`・`&`・`|`・`<`・`>`の
/// 直後）だけである。`a#b`のような語の途中の`#`と、引用符の中の`#`は文字のまま
/// 残る。閉じていない引用符の後ろは引用符の中とみなし、`parse`が構文errorにする。
pub fn strip_comment(line: &[u8]) -> &[u8] {
    let mut quote = None;
    for (index, &byte) in line.iter().enumerate() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'#') if index == 0 || ends_word(line[index - 1]) => return &line[..index],
            (None, _) => {}
        }
    }
    line
}

/// 1行を`;`、`&`、`&&`、`||`で区切り、各pipelineの部分と、その後ろの区切りを
/// 順に返す。最後の部分の区切りは`None`である。引用符の中の`;`、`&`、`|`は
/// 区切らない。閉じていない引用符は行末まで1つの部分として返し、`parse`が
/// 構文errorにする。
pub fn split_list(
    line: &[u8],
) -> impl Iterator<Item = Result<(&[u8], Option<Connector>), &'static str>> {
    let mut rest = Some(line);
    core::iter::from_fn(move || {
        let current = rest?;
        let mut quote = None;
        let mut index = 0;
        while index < current.len() {
            let byte = current[index];
            match (quote, byte) {
                (Some(open), _) if byte == open => quote = None,
                (Some(_), _) => {}
                (None, b'"' | b'\'') => quote = Some(byte),
                (None, b';') => {
                    rest = Some(&current[index + 1..]);
                    return Some(Ok((&current[..index], Some(Connector::Then))));
                }
                (None, b'&') if current.get(index + 1) == Some(&b'&') => {
                    rest = Some(&current[index + 2..]);
                    return Some(Ok((&current[..index], Some(Connector::And))));
                }
                (None, b'&') => {
                    rest = Some(&current[index + 1..]);
                    return Some(Ok((&current[..index], Some(Connector::Background))));
                }
                (None, b'|') if current.get(index + 1) == Some(&b'|') => {
                    rest = Some(&current[index + 2..]);
                    return Some(Ok((&current[..index], Some(Connector::Or))));
                }
                (None, _) => {}
            }
            index += 1;
        }
        rest = None;
        Some(Ok((current, None)))
    })
}

/// `line`の全pipelineを実行前に検査する。`;`と`&`の後ろの空は許すが、
/// 区切りの前の空と、`&&`・`||`の後ろの空は構文errorである。
pub fn check_list(line: &[u8]) -> Result<(), &'static str> {
    let mut previous: Option<Connector> = None;
    for item in split_list(line) {
        let (segment, connector) = item?;
        let empty = parse(segment, CHECK_PARAMS)?.is_none();
        match (empty, connector, previous) {
            // 空行と、末尾の`;`・`&`の後ろの空。
            (true, None, None | Some(Connector::Then | Connector::Background)) => {}
            (true, None, Some(_)) => return Err("missing command after '&&' or '||'"),
            (true, Some(_), _) => {
                return Err("missing command before ';', '&', '&&' or '||'");
            }
            (false, _, _) => {}
        }
        previous = connector;
    }
    Ok(())
}

/// `status`を10進数で`buffer`へ書き、書いた部分を返す。
pub fn format_status(status: i32, buffer: &mut [u8; 11]) -> &[u8] {
    let mut digits = [0u8; 10];
    let mut len = 0;
    let mut value = status.unsigned_abs();
    loop {
        digits[len] = b'0' + (value % 10) as u8;
        len += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    let mut out = 0;
    if status < 0 {
        buffer[0] = b'-';
        out = 1;
    }
    for &digit in digits[..len].iter().rev() {
        buffer[out] = digit;
        out += 1;
    }
    &buffer[..out]
}

#[cfg(test)]
mod tests {
    use super::{
        CHECK_PARAMS, Connector, LINE_MAX, LineBuffer, LineTooLong, MAX_STAGES, Params, Pipeline,
        Token, check_list, format_status, parse, parse_code, resolve, split_list, strip_comment,
        tokens,
    };
    use minios_abi::syscall::{MAX_PATH_LEN, SPAWN_MAX_ARGC};

    fn word(text: &str) -> Token<'_> {
        Token::Word {
            text: text.as_bytes(),
            quoted: false,
        }
    }

    fn quoted(text: &str) -> Token<'_> {
        Token::Word {
            text: text.as_bytes(),
            quoted: true,
        }
    }

    fn lex(line: &str) -> Vec<Result<Token<'_>, &'static str>> {
        tokens(line.as_bytes()).collect()
    }

    /// pipelineを、各commandの`argv`と`<`・`>`のfile名だけの形にする。
    type Shape<'a> = (Vec<Vec<&'a str>>, Option<&'a str>, Option<&'a str>);

    fn text(bytes: &[u8]) -> &str {
        core::str::from_utf8(bytes).unwrap()
    }

    fn shape<'a>(pipeline: &Pipeline<'a>) -> Shape<'a> {
        let stages = pipeline.stages[..pipeline.count]
            .iter()
            .map(|stage| {
                stage.argv[..stage.argc]
                    .iter()
                    .map(|&arg| text(arg))
                    .collect()
            })
            .collect();
        (stages, pipeline.input.map(text), pipeline.output.map(text))
    }

    fn parsed(line: &str) -> Shape<'_> {
        let pipeline = parse(line.as_bytes(), CHECK_PARAMS)
            .unwrap_or_else(|message| panic!("{line:?}: {message}"))
            .unwrap_or_else(|| panic!("{line:?} parsed as an empty line"));
        shape(&pipeline)
    }

    fn rejected(line: &str) -> &'static str {
        match parse(line.as_bytes(), CHECK_PARAMS) {
            Err(message) => message,
            Ok(_) => panic!("{line:?} was accepted"),
        }
    }

    fn segments(line: &str) -> Vec<(&str, Option<Connector>)> {
        split_list(line.as_bytes())
            .map(|item| {
                let (segment, connector) = item.unwrap();
                (text(segment), connector)
            })
            .collect()
    }

    /// `bytes`を1個ずつ`push`し、終わった行を順に返す。
    fn feed(buffer: &mut LineBuffer, bytes: &[u8]) -> Vec<Result<Vec<u8>, LineTooLong>> {
        let mut lines = Vec::new();
        for &byte in bytes {
            if let Some(line) = buffer.push(byte) {
                lines.push(line.map(<[u8]>::to_vec));
            }
        }
        lines
    }

    // Catches an operator glued to a word staying inside the word, or
    // tabs and the CR of a CRLF line becoming part of a word.
    #[test]
    fn splits_words_and_single_character_operators() {
        assert_eq!(
            lex("echo hello  world"),
            vec![Ok(word("echo")), Ok(word("hello")), Ok(word("world"))]
        );
        assert_eq!(
            lex("cat<in|wc>out"),
            vec![
                Ok(word("cat")),
                Ok(Token::Op(b'<')),
                Ok(word("in")),
                Ok(Token::Op(b'|')),
                Ok(word("wc")),
                Ok(Token::Op(b'>')),
                Ok(word("out")),
            ]
        );
        assert_eq!(lex("\techo\ta\r"), vec![Ok(word("echo")), Ok(word("a"))]);
        assert_eq!(lex(" \t\r"), vec![]);
    }

    // Catches quotes being kept in the word, spaces or operators inside quotes
    // splitting the word, or the empty quoted word disappearing.
    #[test]
    fn quoted_words_keep_spaces_and_operators() {
        assert_eq!(
            lex("echo \"my notes.txt\" 'a | b' \"\""),
            vec![
                Ok(word("echo")),
                Ok(quoted("my notes.txt")),
                Ok(quoted("a | b")),
                Ok(quoted("")),
            ]
        );
        assert_eq!(lex("\"it's\""), vec![Ok(quoted("it's"))]);
        assert_eq!(
            lex("\"a\"|wc"),
            vec![Ok(quoted("a")), Ok(Token::Op(b'|')), Ok(word("wc"))]
        );
    }

    // Catches a malformed quote being skipped so that the rest of the line
    // runs as words.
    #[test]
    fn malformed_quotes_end_the_line_with_one_error() {
        assert_eq!(lex("\"oops a b"), vec![Err("unterminated quote")]);
        assert_eq!(
            lex("echo a\"b c"),
            vec![Ok(word("echo")), Err("quotes must enclose a whole word")]
        );
        assert_eq!(
            lex("\"a\"b c"),
            vec![Err("quotes must enclose a whole word")]
        );
        assert_eq!(lex("a\"b\""), vec![Err("quotes must enclose a whole word")]);
    }

    // Catches stages losing arguments, or redirections attaching to the
    // wrong end of the pipeline.
    #[test]
    fn parses_pipelines_and_redirections() {
        assert_eq!(
            parsed("echo a b c | cat | wc"),
            (
                vec![vec!["echo", "a", "b", "c"], vec!["cat"], vec!["wc"]],
                None,
                None
            )
        );
        assert_eq!(
            parsed("wc < in.txt > out.txt"),
            (vec![vec!["wc"]], Some("in.txt"), Some("out.txt"))
        );
        assert_eq!(
            parsed("cat < a | wc > b"),
            (vec![vec!["cat"], vec!["wc"]], Some("a"), Some("b"))
        );
        assert_eq!(
            parsed("> out echo hi"),
            (vec![vec!["echo", "hi"]], None, Some("out"))
        );
        for blank in ["", "  ", "\t\r"] {
            assert!(parse(blank.as_bytes(), CHECK_PARAMS).unwrap().is_none());
        }
    }

    // Catches a misplaced operator being accepted, which would spawn a
    // command with a missing stage or a dropped redirection.
    #[test]
    fn rejects_misplaced_operators() {
        for (line, message) in [
            ("| wc", "syntax error near '|'"),
            ("cat | | wc", "syntax error near '|'"),
            ("cat >| x", "syntax error near '|'"),
            ("cat |", "missing command"),
            ("> out", "missing command"),
            ("cat >", "missing file name after redirection"),
            ("cat > > x", "syntax error near redirection"),
            (
                "cat < x < y",
                "'<' is only allowed once on the first command",
            ),
            (
                "cat | wc < x",
                "'<' is only allowed once on the first command",
            ),
            ("cat > x > y", "'>' is only allowed once"),
            ("cat > x | wc", "'>' is only allowed on the last command"),
        ] {
            assert_eq!(rejected(line), message, "{line:?}");
        }
    }

    // Catches the limits drifting from the process table and `spawn`'s argv
    // limit, which would fail later and less clearly in the kernel.
    #[test]
    fn limits_pipeline_length_and_arguments() {
        let stages = ["cat"; MAX_STAGES].join(" | ");
        assert_eq!(parsed(&stages).0.len(), MAX_STAGES);
        assert_eq!(
            rejected(&format!("{stages} | wc")),
            "too many commands in a pipeline (max 7)"
        );

        let arguments = ["x"; SPAWN_MAX_ARGC].join(" ");
        assert_eq!(parsed(&arguments).0[0].len(), SPAWN_MAX_ARGC);
        assert_eq!(rejected(&format!("{arguments} x")), "too many arguments");
    }

    /// 対話shellと同じ、backgroundもscriptの引数も無い特殊parameter。
    const NOTHING: Params<'static> = Params {
        status: b"0",
        last_background: None,
        name: b"sh",
        args: &[],
        count: b"0",
    };

    // Catches quoted or partial `$?`/`$!` being replaced, or `$!` leaving an
    // empty argument when nothing has run in the background.
    #[test]
    fn special_parameters_expand_only_unquoted_words() {
        let params = Params {
            status: b"3",
            last_background: Some(b"12"),
            ..NOTHING
        };
        let pipeline = parse(b"echo $? '$?' \"$!\" $! $?x > $?", params)
            .unwrap()
            .unwrap();
        assert_eq!(
            shape(&pipeline),
            (
                vec![vec!["echo", "3", "$?", "$!", "12", "$?x"]],
                None,
                Some("3")
            )
        );

        let pipeline = parse(b"kill $!", NOTHING).unwrap().unwrap();
        assert_eq!(shape(&pipeline), (vec![vec!["kill"]], None, None));
    }

    // Catches `$1`..`$9` reading the wrong argument, a missing argument
    // leaving an empty word, `$10` being read as `$1` followed by `0`, or a
    // redirect to a missing argument silently taking the next word.
    #[test]
    fn positional_parameters_expand_to_script_arguments() {
        let params = Params {
            name: b"a.sh",
            args: &[b"x", b"y z"],
            count: b"2",
            ..NOTHING
        };
        let pipeline = parse(b"echo $0 $# $1 $2 $3 '$1' $10 $1x > $1", params)
            .unwrap()
            .unwrap();
        assert_eq!(
            shape(&pipeline),
            (
                vec![vec!["echo", "a.sh", "2", "x", "y z", "$1", "$10", "$1x"]],
                None,
                Some("x")
            )
        );
        assert_eq!(
            parse(b"echo $0 $# $1", NOTHING).map(|pipeline| shape(&pipeline.unwrap())),
            Ok((vec![vec!["echo", "sh", "0"]], None, None))
        );
        for line in ["echo > $1 extra", "cat < $3", "echo > $!"] {
            assert_eq!(
                parse(line.as_bytes(), NOTHING).map(|_| ()),
                Err("ambiguous redirect"),
                "{line}"
            );
        }
        // 構文検査は実行時の値に左右されない。
        assert_eq!(check_list(b"echo hi > $1; cat < $9 > $!"), Ok(()));
    }

    // Catches a single `|` being taken as `||`, connectors inside quotes
    // splitting the line, or a trailing connector losing its empty segment.
    #[test]
    fn splits_lists_at_unquoted_connectors() {
        assert_eq!(
            segments("a; b"),
            vec![("a", Some(Connector::Then)), (" b", None)]
        );
        assert_eq!(
            segments("a && b || c & d"),
            vec![
                ("a ", Some(Connector::And)),
                (" b ", Some(Connector::Or)),
                (" c ", Some(Connector::Background)),
                (" d", None),
            ]
        );
        assert_eq!(segments("a | b"), vec![("a | b", None)]);
        assert_eq!(
            segments("echo \"a;b && c\" '|| d'"),
            vec![("echo \"a;b && c\" '|| d'", None)]
        );
        assert_eq!(
            segments("a &"),
            vec![("a ", Some(Connector::Background)), ("", None)]
        );
        assert_eq!(
            segments("a ||| b"),
            vec![("a ", Some(Connector::Or)), ("| b", None)]
        );
        assert_eq!(segments("echo \"a; b"), vec![("echo \"a; b", None)]);
    }

    // Catches a `#` inside a word or inside quotes starting a comment, or a
    // comment after an operator being kept as a command.
    #[test]
    fn strips_comments_that_start_a_word() {
        for (line, kept) in [
            ("# whole line", ""),
            ("echo a # note", "echo a "),
            ("echo a\t#note", "echo a\t"),
            ("echo a;# c", "echo a;"),
            ("sleep 1 &# c", "sleep 1 &"),
            ("echo a|#c", "echo a|"),
            ("wc <#c", "wc <"),
            ("echo a#b", "echo a#b"),
            ("echo '# not' \"#\" x", "echo '# not' \"#\" x"),
            ("echo \"a # b", "echo \"a # b"),
            ("echo 'a' #c", "echo 'a' "),
            ("", ""),
        ] {
            assert_eq!(text(strip_comment(line.as_bytes())), kept, "{line:?}");
        }
    }

    // Catches a line with a syntax error in a later pipeline running its
    // earlier pipelines first.
    #[test]
    fn checks_every_pipeline_before_running_any() {
        for line in ["", "a", "a;", "a &", "a; b", "a && b || c", "a & b &"] {
            assert_eq!(check_list(line.as_bytes()), Ok(()), "{line:?}");
        }
        for (line, message) in [
            ("a &&", "missing command after '&&' or '||'"),
            ("a ||", "missing command after '&&' or '||'"),
            ("; a", "missing command before ';', '&', '&&' or '||'"),
            ("&& a", "missing command before ';', '&', '&&' or '||'"),
            ("a ;; b", "missing command before ';', '&', '&&' or '||'"),
            ("a &&& b", "missing command before ';', '&', '&&' or '||'"),
            ("a & & b", "missing command before ';', '&', '&&' or '||'"),
            ("echo a && | wc", "syntax error near '|'"),
            ("echo ok; echo \"oops", "unterminated quote"),
        ] {
            assert_eq!(check_list(line.as_bytes()), Err(message), "{line:?}");
        }
    }

    // Catches `exit $?` failing to reproduce a status the shell printed,
    // including the most negative code a child can exit with.
    #[test]
    fn exit_codes_round_trip_through_status_text() {
        for code in [0, 1, 2, 75, 127, 255, -1, i32::MAX, i32::MIN] {
            let mut buffer = [0u8; 11];
            let written = format_status(code, &mut buffer);
            assert_eq!(text(written), code.to_string());
            assert_eq!(parse_code(written), Some(code));
        }
        assert_eq!(parse_code(b"-0"), Some(0));
        for bad in [
            "",
            "-",
            "+1",
            "--1",
            "1a",
            " 1",
            "2147483648",
            "-2147483649",
        ] {
            assert_eq!(parse_code(bad.as_bytes()), None, "{bad:?}");
        }
    }

    // Catches a bare command name not reaching `/BIN`, a path being
    // rewritten, or an overlong name overrunning the path buffer.
    #[test]
    fn resolves_bare_names_under_bin() {
        let mut buffer = [0u8; MAX_PATH_LEN];
        assert_eq!(resolve(b"cat", &mut buffer), b"/BIN/CAT.ELF");
        assert_eq!(resolve(b"Wc", &mut buffer), b"/BIN/WC.ELF");
        assert_eq!(resolve(b"./run.elf", &mut buffer), b"./run.elf");
        assert_eq!(resolve(b"DOCS/ECHO.ELF", &mut buffer), b"DOCS/ECHO.ELF");

        let long = vec![b'a'; MAX_PATH_LEN];
        let resolved = resolve(&long, &mut buffer);
        assert_eq!(resolved.len(), MAX_PATH_LEN);
        assert!(resolved.starts_with(b"/BIN/AAAA"));
    }

    // Catches a full line being rejected, an overlong line being run cut
    // short, or the overflow state leaking into the next line.
    #[test]
    fn assembles_lines_and_rejects_overlong_ones() {
        let mut buffer = LineBuffer::new();
        assert!(buffer.is_empty());
        assert_eq!(feed(&mut buffer, b"echo a"), vec![]);
        assert!(!buffer.is_empty());
        assert_eq!(
            feed(&mut buffer, b"\n\n"),
            vec![Ok(b"echo a".to_vec()), Ok(vec![])]
        );
        assert!(buffer.is_empty());

        let mut full = vec![b'x'; LINE_MAX];
        full.push(b'\n');
        assert_eq!(feed(&mut buffer, &full), vec![Ok(vec![b'x'; LINE_MAX])]);

        let mut over = vec![b'x'; LINE_MAX + 1];
        over.extend_from_slice(b"\nnext\n");
        assert_eq!(
            feed(&mut buffer, &over),
            vec![Err(LineTooLong), Ok(b"next".to_vec())]
        );
    }

    // Catches the last line without a newline being dropped at EOF, and an
    // overlong last line disappearing without the error the newline case
    // reports.
    #[test]
    fn reports_the_final_line_at_eof() {
        let mut buffer = LineBuffer::new();
        assert_eq!(buffer.finish(), None);

        assert_eq!(
            feed(&mut buffer, b"echo a\necho b"),
            vec![Ok(b"echo a".to_vec())]
        );
        assert_eq!(buffer.finish(), Some(Ok(&b"echo b"[..])));
        assert_eq!(buffer.finish(), None);

        assert_eq!(feed(&mut buffer, &[b'x'; LINE_MAX + 1]), vec![]);
        assert_eq!(buffer.finish(), Some(Err(LineTooLong)));
        assert!(buffer.is_empty());
    }
}
