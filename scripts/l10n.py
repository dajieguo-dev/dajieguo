#!/usr/bin/env python3
"""应用的多语言。`l10n/<语言>.json` 是「简体中文原文 → 译文」的对照表，代码里用 `::djg_l10n::t!("原文")` 取当前语言的说法。

  scripts/l10n.py rewrite [文件…]   把 crates/ 里的中文字符串改成 t!(…)；拿不准的原样留着并列出来，留给人工
  scripts/l10n.py extract           列出代码里全部 t!(…) 的原文（去重），一行一条 JSON
  scripts/l10n.py check             自检：还有哪些中文字符串没走 t!，各语言的译文缺了哪些、占位符对不对
  scripts/l10n.py check --ratchet   棘轮检查：各语言缺译数不得超过 l10n/missing-baseline.json（只许下降）
  scripts/l10n.py merge [目录]      把 l10n/inbox/ 里的译文（<语言>-*.json，键是原文）合并成 l10n/<语言>.json
  scripts/l10n.py plist <目录> app|helper   生成 .app 里的 Resources/<语言>.lproj/InfoPlist.strings（打包脚本会调）
                                    ：系统弹窗、Dock、访达里按系统语言显示的名字和授权说明，译文在 l10n/plist/<语言>.json

`check` 以代码为准：以后新写的界面文字，中文也要包在 t! 里，发版前跑一次 check。
"""

import collections
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
L10N = ROOT / "l10n"
CRATES = ROOT / "crates"
# 十种语言的代码（与官网语言目录一致）；第一种是基准语言（原文就是它，没有对照表）。
LANGUAGES = ["zh-CN", "zh-TW", "en", "ja", "ko", "es", "fr", "de", "pt-BR", "ru"]

# 汉字，加上中文标点（、。「」等）和全角符号（，：？！（)）。只有这些的字串也要翻：别的语言里标点不一样。
CJK = re.compile(r"[\u3400-\u9fff\u3000-\u303f\uff00-\uffef]")
# 格式串里写名字的占位符：{x}、{x:?}
NAMED = re.compile(r"(?<!\{)\{([A-Za-z_][A-Za-z0-9_]*)(?::([^{}]*))?\}(?!\})")
# 译文里必须原样保留的占位符
PLACEHOLDER = re.compile(r"\{\}|\{[0-9]+\}|\{[A-Za-z_][A-Za-z0-9_]*\}")


def placeholders(text):
    """译文和原文的占位符是否一致，按这里的规则比：`{}`、`{0}`、`{1}` 都算「第几个位置参数」（译文调语序时
    允许把 `{}` 改写成带编号的写法），带名字的按名字算。返回归一化后的多重集合。"""
    inner = (p[1:-1] for p in PLACEHOLDER.findall(text))
    return collections.Counter("{}" if n == "" or n.isdigit() else p for p, n in zip(PLACEHOLDER.findall(text), inner))

T = "::djg_l10n::t!"
# 第一个参数是格式串的宏
FORMAT_MACROS = {"format", "format_args", "anyhow", "bail", "ensure", "panic", "todo", "unimplemented"}
# 格式串后面还有别的内容要先求值的宏：把译文整个当作一个参数
WRITE_MACROS = {"write", "writeln", "assert", "assert_eq", "assert_ne", "debug_assert", "debug_assert_eq", "debug_assert_ne"}
# 这些是拿字串去「匹配」而不是「显示」的：翻了反而对不上
MATCH_CALLS = {"contains", "starts_with", "ends_with", "replace", "replacen", "find", "rfind", "split", "splitn",
               "rsplitn", "trim_matches", "trim_start_matches", "trim_end_matches", "eq_ignore_ascii_case"}


# ---------------------------------------------------------------- 词法分析

class Tok:
    __slots__ = ("kind", "text", "start", "end", "raw", "line")

    def __init__(self, kind, text, start, end, raw, line):
        self.kind, self.text, self.start, self.end, self.raw, self.line = kind, text, start, end, raw, line


def tokenize(src):
    """把 Rust 源码切成空白、注释、字符串、字符、括号、标点、词。字符串的 text 是转义之后的内容，raw 是源码里的写法。"""
    toks, i, n, line = [], 0, len(src), 1
    while i < n:
        c = src[i]
        if c.isspace():
            j = i + 1
            while j < n and src[j].isspace():
                j += 1
            toks.append(Tok("ws", src[i:j], i, j, "", line))
            line += src.count("\n", i, j)
            i = j
        elif src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            toks.append(Tok("comment", src[i:j], i, j, "", line))
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            toks.append(Tok("comment", src[i:j], i, j, "", line))
            line += src.count("\n", i, j)
            i = j
        elif c == '"':
            j, body = i + 1, []
            while j < n and src[j] != '"':
                if src[j] == "\\":
                    body.append(src[j:j + 2])
                    j += 2
                else:
                    body.append(src[j])
                    j += 1
            raw = src[i:j + 1]
            toks.append(Tok("string", unescape("".join(body)), i, j + 1, raw, line))
            line += raw.count("\n")
            i = j + 1
        elif c == "'":
            # 字符字面量 'x'、'\n'、'\u{4e2d}'；后面不是这些就是生命周期
            if i + 1 < n and src[i + 1] == "\\":
                j = i + 2
                while j < n and src[j] != "'" and src[j] != "\\":
                    j += 1
                j += 1  # 结尾的那个单引号
            elif i + 2 < n and src[i + 2] == "'":
                j = i + 3
            else:
                j = i + 1
            toks.append(Tok("char" if j > i + 1 else "punct", src[i:j], i, j, "", line))
            i = j
        elif c.isalnum() or c == "_" or not c.isascii():
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] == "_" or not src[j].isascii()):
                j += 1
            word = src[i:j]
            # 原始字符串 r"…"、r#"…"#、br#"…"#（r#type 这种原始标识符后面跟的不是引号）
            # 原始字符串 r#"…"#：词只扫到 r，后面的 # 要单独看
            hashes = len(src[j:]) - len(src[j:].lstrip("#")) if word in ("r", "br") and src[j:j + 1] == "#" else 0
            j += hashes
            word = src[i:j]
            m = re.fullmatch(r"(b?r)(#*)", word)
            if m and src.startswith('"', j):
                close = '"' + m.group(2)
                k = src.find(close, j + 1)
                k = n - len(close) if k < 0 else k
                raw = src[i:k + len(close)]
                toks.append(Tok("string", raw[j + 1:k], i, k + len(close), raw, line))
                line += raw.count("\n")
                i = k + len(close)
            else:
                toks.append(Tok("word", word, i, j, "", line))
                i = j
        elif c in "()[]{}":
            toks.append(Tok("paren", c, i, i + 1, "", line))
            i += 1
        elif c == "." and i + 1 < n and (src[i + 1].isalnum() or src[i + 1] == "_"):
            toks.append(Tok("punct", ".", i, i + 1, "", line))
            i += 1
        else:
            j = i + 1
            while j < n and not src[j].isspace() and src[j] not in "\"'()[]{}" and not (src[j].isalnum() or src[j] == "_" or src[j] == "."):
                j += 1
            toks.append(Tok("punct", src[i:j], i, j, "", line))
            i = j
    return toks


def unescape(text):
    out, i = [], 0
    table = {"n": "\n", "t": "\t", "r": "\r", "0": "\0", "\\": "\\", '"': '"', "'": "'"}
    while i < len(text):
        if text[i] == "\\" and i + 1 < len(text):
            c = text[i + 1]
            if c == "\n":  # 续行：吃掉换行和下一行开头的空白
                i += 2
                while i < len(text) and text[i] in " \t":
                    i += 1
            elif c in table:
                out.append(table[c])
                i += 2
            elif c == "u" and text[i + 2:i + 3] == "{":
                end = text.index("}", i)
                out.append(chr(int(text[i + 3:end], 16)))
                i = end + 1
            elif c == "x":
                out.append(chr(int(text[i + 2:i + 4], 16)))
                i += 4
            else:
                out.append(text[i:i + 2])
                i += 2
        else:
            out.append(text[i])
            i += 1
    return "".join(out)


def code(toks):
    return [t for t in toks if t.kind not in ("ws", "comment")]


# ---------------------------------------------------------------- 找到每一个字串，判断怎么处理

def contexts(code, upto):
    """第 upto 个 token 之前，按顺序记下每层括号里「括号前面的那个东西」。"""
    stack, prev = [], None
    for k, t in enumerate(code[:upto]):
        if t.kind == "paren":
            if t.text in "([{":
                stack.append(prev)
            elif stack:
                stack.pop()
        # 宏调用 format!( … 记成 "format!"，log::error!( … 记成 "log::error!"
        if t.text == "!" and k and code[k - 1].kind == "word":
            path = code[k - 3].text + "::" if k >= 3 and code[k - 2].text == "::" else ""
            prev = path + code[k - 1].text + "!"
        elif t.text != "!":
            prev = t.text
    return stack


def call(before):
    """before 的最后一个 token 是 `(`：如果它前面是宏调用 `xxx!(` 或 `路径::xxx!(`，返回 (宏名, 前面的路径)。"""
    if len(before) < 3 or before[-2].text != "!" or before[-3].kind != "word":
        return None
    name, path, k = before[-3].text, [], len(before) - 3
    # `::名字` 必须和前面的词连着写才算同一条路径：`return ::djg_l10n::t!` 里的 return 不是
    while k >= 2 and before[k - 1].text == "::" and before[k - 2].kind == "word" and before[k - 3:k] and before[k - 3].end == before[k - 2].start:
        path.append(before[k - 2].text)
        k -= 2
    return name, "::".join(reversed(path))


def matching_close(code, index):
    """code[index] 是左括号，返回配对的右括号的序号。"""
    depth = 0
    for k in range(index, len(code)):
        if code[k].kind == "paren":
            depth += 1 if code[k].text in "([{" else -1
            if depth == 0:
                return k
    return None


def statement_head_is_const(code, index, in_brackets):
    """往前找到这条语句的开头，中间出现过 const / static 就是常量。`in_brackets[k]` 为真的分号在方括号里（[&str; 7]），不算结尾。"""
    before = code[:index]
    for k in range(len(before) - 1, -1, -1):
        t = before[k]
        if t.text in ";{}" and not (t.text == ";" and in_brackets[k]):
            return False
        # 'static 是生命周期，不是 static
        if t.kind == "word" and t.text in ("const", "static") and not (k and before[k - 1].text == "'"):
            return True
    return False


def square_bracket_depths(code):
    """每个 token 是否在方括号里面。"""
    inside, depth = [], 0
    for t in code:
        if t.text == "[":
            depth += 1
        inside.append(depth > 0)
        if t.text == "]":
            depth -= 1
    return inside


def has_named_args(code, start, end):
    """code[start:end] 是 format! 的参数：顶层有没有 `名字 = 值`（这种写法没法自动改）。"""
    depth = 0
    for k in range(start, end):
        t = code[k]
        if t.kind == "paren":
            depth += 1 if t.text in "([{" else -1
        elif depth == 0 and t.text == "=" and code[k - 1].kind == "word":
            return code[k - 1].text
    return None


# 文件名、路径这一类 ASCII 名字里带了中文，但不是给人读的句子（辅助程序的 App 包名）
NOT_TEXT = {"大结果 Computer.app"}


def test_module_ranges(code):
    """`#[cfg(test)] mod x { … }` 整块的 token 序号范围：测试里的中文不用翻。"""
    ranges = []
    for k in range(len(code) - 10):
        # `# [ cfg ( test ) ] mod 名字 {`：左花括号是第 9 个（从 0 数）
        if [t.text for t in code[k:k + 8]] == ["#", "[", "cfg", "(", "test", ")", "]", "mod"] and code[k + 9].text == "{":
            ranges.append((k, matching_close(code, k + 9)))
    return ranges


def enclosing_call(code, k):
    """code[k] 所在的最内层宏调用 `xxx!( … )`：(宏名, 左括号的序号, 它是第几个参数, 右括号的序号)。没有就是 None。"""
    depth, j = 0, k - 1
    while j >= 0:
        t = code[j]
        if t.kind == "paren":
            if t.text in ")]}":
                depth += 1
            elif depth == 0:
                name = call(code[:j + 1])
                if name and name[1] in ("", "anyhow", "std", "clap"):
                    inner, commas = 0, 0
                    for u in code[j + 1:k]:
                        if u.kind == "paren":
                            inner += 1 if u.text in "([{" else -1
                        elif inner == 0 and u.text == ",":
                            commas += 1
                    return name[0], j, commas, matching_close(code, j)
                # 普通的括号（函数调用、元组）：越过它继续往外找
            else:
                depth -= 1
        j -= 1
    return None


# 消息是第几个参数：write!(f, "…") 是第 1 个，assert_eq!(a, b, "…") 是第 2 个，format!("…") 是第 0 个。
MESSAGE_AT = {
    "format": 0, "format_args": 0, "anyhow": 0, "bail": 0, "panic": 0, "todo": 0, "unimplemented": 0,
    "println": 0, "eprintln": 0, "print": 0, "eprint": 0,
    "ensure": 1, "write": 1, "writeln": 1, "assert": 1, "debug_assert": 1,
    "assert_eq": 2, "assert_ne": 2, "debug_assert_eq": 2, "debug_assert_ne": 2,
}
# 这些宏只收字符串字面量当消息：译文要作为参数传进去（"{}", t!(…)）
KEEP_MACRO = {"ensure", "write", "writeln", "assert", "debug_assert", "assert_eq", "assert_ne", "debug_assert_eq",
              "debug_assert_ne", "panic", "todo", "unimplemented", "anyhow", "bail",
              "println", "eprintln", "print", "eprint"}
# 按位置的占位符：{}、{0}、{:.1}、{0:>5}
POSITIONAL = re.compile(r"(?<!\{)\{([0-9]*)(?::([^{}]*))?\}(?!\})")


def positional_args(code, src, start, end):
    """code[start:end] 是格式串后面的那一段，按顶层的逗号切开，每一段在源码里的文本。"""
    parts, depth, begin = [], 0, None
    for k in range(start, end):
        t = code[k]
        if t.kind == "paren":
            depth += 1 if t.text in "([{" else -1
        elif depth == 0 and t.text == ",":
            if begin is not None:
                parts.append(src[code[begin].start:code[k - 1].end])
            begin = None
        elif begin is None:
            begin = k
    if begin is not None:
        parts.append(src[code[begin].start:code[end - 1].end])
    return parts


def rewrite_positional(text, args):
    """格式串里的 {}、{0} 全部改成带名字的 {p0}、{p1}；带格式的（{:.1}）先把值 format 好。
    返回 (新格式串, 具名参数的源码)；占位符和参数个数对不上就返回 None。"""
    named, next_index = [], 0
    def sub(m):
        nonlocal next_index
        n = int(m.group(1)) if m.group(1) else next_index
        next_index = n + 1
        if n >= len(args):
            raise IndexError
        value = args[n]
        if m.group(2):
            # 参数本身可能是带点的表达式，所以用 {0:…} 按位置写格式
            value = f'format!("{{0:{m.group(2)}}}", {value})'
        named.append(f"p{n}: {value}")
        return "{p" + str(n) + "}"
    try:
        return POSITIONAL.sub(sub, text), named
    except IndexError:
        return None


def rewrite_named(text):
    """格式串里的 {x}、{x:?}：占位符统一成 {x}，值（带格式的先 format 好）作为具名参数传进去。"""
    named = []
    def sub(m):
        name, spec = m.group(1), m.group(2)
        arg = f"{name}: {name}" if spec is None else f'{name}: format!("{{{name}:{spec}}}")'
        if arg not in named:  # 同一个占位符出现多次，参数只传一遍
            named.append(arg)
        return "{" + name + "}"
    return NAMED.sub(sub, text), named


def literal(text, tok):
    return tok.raw if text == tok.text else json.dumps(text, ensure_ascii=False)


def ignored(src, line):
    """这个字串所在的语句里有没有 l10n:ignore：从它所在的行往上找，碰到空行就停（一条语句可能折成好几行）。"""
    lines = src.splitlines()
    for text in reversed(lines[max(0, line - 15):line]):
        if not text.strip():
            return False
        if "l10n:ignore" in text:
            return True
    return False


def analyze(src, rel):
    """返回 (edits, manual, auto)。edits：(start, end, 替换成什么)；manual：(文件, 行, 原文, 原因)；auto：(文件, 行, 原文)。"""
    code_ = code(tokenize(src))
    in_brackets = square_bracket_depths(code_)
    tests = test_module_ranges(code_)
    edits, manual, auto = [], [], []
    for k, t in enumerate(code_):
        if t.kind != "string" or not CJK.search(t.text) or t.text in NOT_TEXT or any(a <= k <= b for a, b in tests):
            continue
        before = code_[:k]
        prev = before[-1] if before else None
        if prev and prev.text == "(" and call(before) == ("t", "djg_l10n"):
            continue  # 已经在 t! 里
        stack = contexts(code_, k)
        inner = stack[-1] if stack else None
        item = (rel, t.line, t.text)
        if ignored(src, t.line):
            continue  # 有意不翻：附近（同一条语句里，往上到空行为止）写了 l10n:ignore
        reason = None
        if len(before) >= 2 and before[-1].text == "[" and before[-2].text == "#":
            reason = "属性"
        elif inner == "error" and len(stack) >= 2 and stack[-2] == "#":
            reason = "thiserror 的 #[error(...)]"
        elif inner and inner in ("command", "arg", "group", "serde", "clap") and len(stack) >= 2 and stack[-2] == "#":
            reason = "派生宏的属性（clap / serde）"
        elif statement_head_is_const(code_, k, in_brackets):
            reason = "const / static"
        elif any(x in ("log", "log!") or (x and x.startswith("log::")) for x in stack):
            continue  # 日志，不用翻
        elif prev and prev.text in ("==", "!="):
            reason = "比较"
        elif inner and inner.rstrip("!") in MATCH_CALLS:
            reason = "用来匹配"
        elif inner == "matches!":
            reason = "matches! 模式"
        if reason:
            manual.append(item + (reason,))
            continue
        macro = enclosing_call(code_, k)
        if macro:
            owner, open_, nth, close = macro
            if owner in MESSAGE_AT and nth == MESSAGE_AT[owner]:
                if has_named_args(code_, open_ + 1, close):
                    manual.append(item + ("format! 里写了 `名字 = 值` 的参数",))
                    continue
                text, named = rewrite_named(t.text)
                if any(m.group(2) for m in POSITIONAL.finditer(text)):
                    # 有 {:.1} 这种带格式的按位置的参数：按顺序的参数全部改成带名字的，值先 format 好
                    moved = rewrite_positional(text, positional_args(code_, src, k + 1, close))
                    if moved is None:
                        manual.append(item + ("按位置的参数带了格式，占位符和参数对不上",))
                        continue
                    text, positional = moved
                    call_text = T + "(" + literal(text, t) + "; " + ", ".join(named + positional) + ")"
                    if owner in KEEP_MACRO:
                        edits.append((t.start, code_[close].start, '"{}", ' + call_text))
                    else:
                        edits.append((before[-3].start, code_[close].end, call_text))
                    auto.append((rel, t.line, text))
                    continue
                named_part = ("; " + ", ".join(named)) if named else ""
                # 分成互不重叠的三处改：宏名删掉（或留着）、格式串换成 t!( 的开头、右括号前补上具名参数。
                # 中间的参数原样不动（它们里面有中文字串的话，由各自的迭代去包 t!）。
                head = ('"{}", ' if owner in KEEP_MACRO else "") + T + "(" + literal(text, t)
                if owner not in KEEP_MACRO:
                    edits.append((before[-3].start, before[-1].end, ""))  # 连 `format!(` 一起删掉
                edits.append((t.start, t.end, head))
                if owner in KEEP_MACRO:
                    edits.append((code_[close].start, code_[close].start, named_part + ")"))
                else:
                    edits.append((code_[close].start, code_[close].end, named_part + ")"))
                auto.append((rel, t.line, text))
                continue
        edits.append((t.start, t.end, T + "(" + t.raw + ")"))
        auto.append(item)
    return edits, manual, auto


def rust_files():
    # djg-l10n 自己的语言表与各 crate 的集成测试目录（tests/）不用翻
    return sorted(
        p
        for p in CRATES.rglob("*.rs")
        if p.relative_to(CRATES).parts[0] != "djg-l10n"
        and "tests" not in p.relative_to(CRATES).parts[1:-1]
    )


def rewrite(paths):
    total, manual_all = 0, []
    for path in paths:
        src = path.read_text(encoding="utf-8")
        rel = path.relative_to(ROOT).as_posix()
        edits, manual, _ = analyze(src, rel)
        manual_all += manual
        # 从后往前改，前面的位置才不会错位；同一个位置先插入的排在后面处理
        for a, b, s in sorted(edits, key=lambda e: (e[0], e[1]), reverse=True):
            src = src[:a] + s + src[b:]
        if edits:
            path.write_text(src, encoding="utf-8")
            total += sum(1 for e in edits if T in e[2])
    print(f"改了 {total} 处；{len(manual_all)} 处需要人工处理：")
    groups = {}
    for rel, line, text, reason in manual_all:
        groups.setdefault(reason, []).append((rel, line, text))
    for reason, items in sorted(groups.items()):
        print(f"\n# {reason}（{len(items)}）")
        for rel, line, text in items:
            print(f"  {rel}:{line}  {text[:60]!r}")
    return total


# ---------------------------------------------------------------- 原文清单与自检

def sources():
    """代码里全部 t!(…) 的原文，按文件、出现顺序去重。"""
    seen, out = set(), []
    for path in rust_files():
        code_ = code(tokenize(path.read_text(encoding="utf-8")))
        for k, t in enumerate(code_):
            if t.kind == "string" and k and code_[k - 1].text == "(" and call(code_[:k]) == ("t", "djg_l10n"):
                if t.text not in seen:
                    seen.add(t.text)
                    out.append(t.text)
    return out


def load(code_):
    path = L10N / f"{code_}.json"
    if not path.exists():
        return None
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or not all(isinstance(v, str) for v in data.values()):
        raise SystemExit(f"l10n/{code_}.json 的顶层必须是「原文 → 译文」的对象")
    return data


def extract():
    for text in sources():
        print(json.dumps(text, ensure_ascii=False))


def check(released=False, ratchet=False):
    ok, have = True, set(sources())
    print(f"代码里的原文共 {len(have)} 条")
    for path in rust_files():
        rel = path.relative_to(ROOT).as_posix()
        _, manual, auto = analyze(path.read_text(encoding="utf-8"), rel)
        for rel, line, text, reason in manual:
            print(f"待处理  {rel}:{line}  {reason}  {text[:50]!r}")
        for rel, line, text in auto:
            print(f"没包 t!  {rel}:{line}  {text[:50]!r}")
        ok = ok and not manual and not auto
    languages = LANGUAGES[1:]
    if released:
        active = json.loads((L10N / "released.json").read_text(encoding="utf-8"))
        if not isinstance(active, list) or len(active) != len(set(active)) or "zh-CN" not in active or not set(active) <= set(LANGUAGES):
            raise SystemExit("l10n/released.json 必须列出有效语言，并包含简体中文")
        languages = [code_ for code_ in languages if code_ in active]
    baseline = {}
    if ratchet and not released:
        baseline = json.loads((L10N / "missing-baseline.json").read_text(encoding="utf-8"))
    for code_ in languages:
        table = load(code_)
        if table is None:
            print(f"缺少    l10n/{code_}.json")
            ok = False
            continue
        missing = sorted(have - table.keys() | {key for key in have & table.keys() if not table[key].strip()})
        stale = sorted(table.keys() - have)
        wrong = sorted(s for s in table.keys() & have if placeholders(s) != placeholders(table[s]))
        for s in ([] if ratchet else missing):
            print(f"缺译文  {code_}  {s[:60]!r}")
        for s in stale:
            print(f"原文已不存在  {code_}  {s[:60]!r}")
        for s in wrong:
            print(f"占位符不一致  {code_}  {s[:60]!r} → {table[s][:60]!r}")
        if ratchet:
            limit = baseline.get(code_, 0)
            if len(missing) > limit:
                print(f"{code_}: 缺译 {len(missing)} 超过棘轮基线 {limit}，请补译文（基线只许下降）")
            ok = ok and len(missing) <= limit and not stale and not wrong
        else:
            ok = ok and not missing and not stale and not wrong
        print(f"{code_}: {len(table)} 条译文，{len(missing)} 缺，{len(stale)} 多余，{len(wrong)} 占位符不对")
    print("通过" if ok else "有问题")
    return ok


# ---------------------------------------------------------------- 合并翻译

def merge(folder):
    """把 l10n/inbox/（或指定目录）里的译文文件合并成 l10n/<语言>.json。
    文件名以语言代码开头就行（<代码>-1.json、<代码>-2a.json、<代码>-plist.json 里的 plist 会单独归档）。
    键必须是已知的原文；缺的条目继续缺（运行时回退到原文），不会写一半。"""
    folder = Path(folder)
    by_lang = {}
    for path in sorted(folder.glob("*.json")):
        # 语言代码本身可能带连字符（pt-BR）：取能对上的最长前缀
        code = next((c for c in sorted(LANGUAGES, key=len, reverse=True) if path.name.startswith(c + "-")), None)
        if code is None:
            raise SystemExit(f"{path.name}: 文件名要以语言代码开头（{', '.join(LANGUAGES)}）")
        by_lang.setdefault(code, []).append(path)
    have = set(sources())
    ok = True
    for code, paths in sorted(by_lang.items()):
        table = load(code) or {}
        for path in paths:
            if path.name.endswith("-plist.json"):
                continue  # 授权说明归 l10n/plist/，不进主表
            for key, value in json.loads(path.read_text(encoding="utf-8")).items():
                if key not in have:
                    print(f"{path.name}: 不是代码里的原文，跳过：{key[:50]!r}")
                    ok = False
                    continue
                if placeholders(key) != placeholders(value):
                    print(f"{path.name}: 占位符不一致，跳过：{key[:40]!r} → {value[:40]!r}")
                    ok = False
                    continue
                if code not in ("zh-CN", "zh-TW", "ja") and CJK.search(value):
                    # 日语本来就用汉字，不在此列
                    print(f"{path.name}: 译文里有汉字，跳过：{key[:40]!r} → {value[:40]!r}")
                    ok = False
                    continue
                table[key] = value
        out = L10N / f"{code}.json"
        # 保留目标文件原有缩进（如 en.json 的 2 空格，其余 1 空格），避免无意义的全文件 diff
        indent = 1
        if out.exists():
            for line in out.read_text(encoding="utf-8").splitlines():
                if line.startswith(" "):
                    indent = len(line) - len(line.lstrip(" "))
                    break
        out.write_text(json.dumps(table, ensure_ascii=False, indent=indent, sort_keys=False) + "\n", encoding="utf-8")
        print(f"{code}: {len(table)} 条 → {out.relative_to(ROOT)}")
    return ok


# ---------------------------------------------------------------- .app 里按语言显示的名字和授权说明

# 语言代码 → macOS 的 .lproj 目录名
LPROJ = {
    "zh-CN": "zh-Hans", "zh-TW": "zh-Hant", "en": "en", "ja": "ja", "ko": "ko", "es": "es", "fr": "fr", "de": "de",
    "pt-BR": "pt-BR", "ru": "ru",
}
# Info.plist 里那几条授权说明的键
USAGE_KEYS = (
    "NSDocumentsFolderUsageDescription", "NSDesktopFolderUsageDescription", "NSDownloadsFolderUsageDescription",
    "NSRemovableVolumesUsageDescription", "NSNetworkVolumesUsageDescription", "NSLocalNetworkUsageDescription",
)


def app_name_in(code, helper=False):
    """这种语言下软件叫什么：中文「大结果」，其他语言 Dajieguo；辅助程序后面带 Computer。"""
    name = {"zh-CN": "大结果", "zh-TW": "大結果"}.get(code, "Dajieguo")
    return name + (" Computer" if helper else "")


def strings_quote(text):
    return '"' + text.replace("\\", "\\\\").replace('"', '\\"') + '"'


def write_plist_strings(resources, kind):
    """往 .app 的 Resources 目录里写十种语言的 InfoPlist.strings：Dock、访达、系统授权弹窗里的名字和说明。
    kind 是 app（主程序，带授权说明）或 helper（电脑操作辅助程序，只有名字）。"""
    for code, folder in LPROJ.items():
        lines = [f"CFBundleName = {strings_quote(app_name_in(code, kind == 'helper'))};",
                 f"CFBundleDisplayName = {strings_quote(app_name_in(code, kind == 'helper'))};"]
        if kind == "app":
            table = json.loads((L10N / "plist" / f"{code}.json").read_text(encoding="utf-8"))
            for key in USAGE_KEYS:
                lines.append(f"{key} = {strings_quote(table[key])};")
        target = Path(resources) / f"{folder}.lproj"
        target.mkdir(parents=True, exist_ok=True)
        (target / "InfoPlist.strings").write_text("\n".join(lines) + "\n", encoding="utf-8")


def check_plist():
    ok = True
    for code in LANGUAGES:
        path = L10N / "plist" / f"{code}.json"
        table = load_path(path) if path.exists() else None
        if table is None or set(table) != set(USAGE_KEYS):
            print(f"缺少或不对  l10n/plist/{code}.json（要有 {len(USAGE_KEYS)} 条授权说明）")
            ok = False
    return ok


def load_path(path):
    data = json.loads(path.read_text(encoding="utf-8"))
    return data if isinstance(data, dict) and all(isinstance(v, str) and v for v in data.values()) else None


if __name__ == "__main__":
    cmd = sys.argv[1] if len(sys.argv) > 1 else "check"
    if cmd == "rewrite":
        rewrite([ROOT / a for a in sys.argv[2:]] or rust_files())
    elif cmd == "extract":
        extract()
    elif cmd == "merge":
        merge(sys.argv[2] if len(sys.argv) > 2 else L10N / "inbox")
    elif cmd == "plist":
        if len(sys.argv) != 4 or sys.argv[3] not in ("app", "helper"):
            raise SystemExit("用法：scripts/l10n.py plist <Resources 目录> app|helper")
        write_plist_strings(sys.argv[2], sys.argv[3])
    elif cmd == "check":
        sys.exit(0 if check(released="--released" in sys.argv[2:], ratchet="--ratchet" in sys.argv[2:]) and check_plist() else 1)
    else:
        raise SystemExit(__doc__)
