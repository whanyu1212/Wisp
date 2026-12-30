//! Small, non-executing subset of TeX for terminal prose. Unknown syntax stays literal.

use super::{BlockRenderer, Event, Range, Tag, TagEnd, UnicodeWidthStr};

const MAX_FORMULA: usize = 4096;
const MAX_DEPTH: usize = 12;

pub(super) fn prose(event: &Event<'_>, quoted: bool) -> bool {
    // A quote's next line has a source-only `>` prefix. Never treat that as a comparison.
    matches!(
        event,
        Event::Text(_)
            | Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough)
            | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough)
    ) || (!quoted && matches!(event, Event::SoftBreak | Event::HardBreak))
}

struct Formula<'a> {
    range: Range<usize>,
    body: &'a str,
    display: bool,
}

fn next_formula<'a>(
    source: &'a str,
    mut at: usize,
    missing: &mut Vec<&'static str>,
) -> Option<Formula<'a>> {
    while let Some(offset) = source[at..].find(['\\', '$', '[']) {
        let start = at + offset;
        let rest = &source[start..];
        let (open, close, display) = if rest.starts_with(r"\[") {
            (2, r"\]", true)
        } else if rest.starts_with(r"\(") {
            (2, r"\)", false)
        } else if rest.starts_with("$$") {
            (2, "$$", true)
        } else if rest.starts_with('$') {
            (1, "$", false)
        } else if rest.starts_with("[\\\n") && rest.as_bytes().get(3) == Some(&b'\\') {
            // Some transcripts contain Markdown hard breaks and bare brackets.
            (3, "\\\n]", true)
        } else {
            at = start
                + if rest.starts_with(r"\\") || rest.starts_with(r"\$") {
                    2
                } else {
                    1
                };
            continue;
        };
        at = start + open;
        let tail = &source[at..];
        if missing.contains(&close) {
            continue;
        }
        let Some(end) = closing_marker(tail, close) else {
            missing.push(close);
            continue;
        };
        let body = &tail[..end];
        let after = at + end + close.len();
        if open == 3 && !body.contains(r"\frac{") {
            at = after;
            continue;
        }
        if open == 1 && !inline_dollars(body, &source[after..]) {
            continue;
        }
        return Some(Formula {
            range: start..after,
            body,
            display,
        });
    }
    None
}

fn closing_marker(tail: &str, marker: &str) -> Option<usize> {
    // Look at each possible start, including overlapping "$$" after an escaped dollar.
    tail.match_indices(marker.as_bytes()[0] as char)
        .find_map(|(at, _)| {
            if !tail[at..].starts_with(marker) {
                return None;
            }
            let escaped = tail[..at].bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1;
            (!escaped).then_some(at)
        })
}

// Avoid pairing prices and shell variable sigils in coding discussions.
fn inline_dollars(body: &str, after: &str) -> bool {
    !body.is_empty()
        && body.trim() == body
        && !body.contains('\n')
        && !body.ends_with(['\\', '/', ':', '+', '-', '*', '='])
        && !after.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '{' | '('))
        && (!body.starts_with(|c: char| c.is_ascii_digit())
            || (!after.starts_with('\\') && body.contains(['+', '=', '^', '/', '*'])))
}

// Pulldown splits escaped delimiters across text events and removes their backslashes.
// Scan only contiguous prose. Replay untouched events so Markdown escapes, entities,
// style and link boundaries outside the formula keep their original source mapping.
pub(super) fn render(
    renderer: &mut BlockRenderer,
    events: &[(Event<'_>, Range<usize>)],
    base: usize,
    source: &str,
    standalone: bool,
) -> Option<String> {
    // Emphasis tags have the range of the whole phrase, even across code or links.
    // Only their own marker belongs to this run.
    let (first_event, first_range) = events.first()?;
    let first = if matches!(first_event, Event::End(_)) {
        first_range.end - 1
    } else {
        first_range.start
    };
    let (last_event, last_range) = events.last()?;
    let last = if matches!(last_event, Event::Start(_)) {
        last_range.start + 1
    } else {
        last_range.end
    };
    let start = if first > 0 && source.as_bytes()[first - 1] == b'\\' {
        first - 1
    } else {
        first
    };
    let raw = source.get(start..last)?;
    if !raw.contains(['\\', '$']) {
        for (event, range) in events {
            renderer.render_event(event, range, base);
        }
        return None;
    }
    let mut cursor = 0;
    let mut pending = events;
    let mut stacked = None;
    // Once a closing marker is absent, never rescan the tail for that marker.
    let mut missing = Vec::new();
    while let Some(formula) = next_formula(raw, cursor, &mut missing) {
        let range = start + formula.range.start..start + formula.range.end;
        let mut parser = Expression {
            rest: formula.body.trim(),
            fraction: None,
        };
        let rendered = (formula.body.len() <= MAX_FORMULA)
            .then(|| parser.parse(0))
            .flatten()
            .filter(|text| !text.is_empty());
        if standalone && formula.display && formula.range == (0..raw.len()) && rendered.is_some() {
            stacked = parser.fraction;
        }
        emit_until(renderer, &mut pending, start + cursor..range.start, base);
        renderer.emit_source(
            rendered.as_deref().unwrap_or(&source[range.clone()]),
            base + range.start,
            base + range.end,
            renderer.style,
        );
        cursor = formula.range.end;
        if renderer.truncated {
            return None;
        }
    }
    emit_until(renderer, &mut pending, start + cursor..last, base);
    stacked
}

fn emit_until(
    renderer: &mut BlockRenderer,
    pending: &mut &[(Event<'_>, Range<usize>)],
    keep: Range<usize>,
    base: usize,
) {
    while let Some(((event, range), tail)) = pending.split_first() {
        if matches!(event, Event::Start(_) | Event::End(_)) {
            let marker = if matches!(event, Event::End(_)) {
                range.end - 1
            } else {
                range.start
            };
            if marker >= keep.end {
                break;
            }
            // Keep the style stack balanced. Pairs inside a formula cancel before
            // the next text event, without swallowing operators from its source.
            renderer.render_event(event, range, base);
            *pending = tail;
            continue;
        }
        if range.start >= keep.end {
            break;
        }
        if range.end > keep.start {
            if keep.start <= range.start && keep.end >= range.end {
                renderer.render_event(event, range, base);
            } else if let Event::Text(text) = event {
                let left = range.start.max(keep.start);
                let right = range.end.min(keep.end);
                if let Some(part) = text.get(left - range.start..right - range.start) {
                    renderer.emit_source(part, base + left, base + right, renderer.style);
                }
            }
        }
        if range.end > keep.end {
            break;
        }
        *pending = tail;
    }
}

struct Expression<'a> {
    rest: &'a str,
    fraction: Option<String>,
}

impl<'a> Expression<'a> {
    fn take(&mut self) -> Option<char> {
        let c = self.rest.chars().next()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    fn group(&mut self, depth: usize) -> Option<String> {
        self.rest = self
            .rest
            .trim_start()
            .strip_prefix("\\\n")
            .unwrap_or(self.rest.trim_start())
            .trim_start();
        self.rest = self.rest.strip_prefix('{')?;
        self.parse(depth + 1).filter(|s| !s.is_empty())
    }

    fn parse(&mut self, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut text = String::new();
        while let Some(c) = self.take() {
            match c {
                '}' => return (depth > 0).then_some(text),
                '{' => return None,
                '\\' => self.command(&mut text, depth)?,
                '^' | '_' => {
                    let arg = if self.rest.starts_with('{') {
                        self.group(depth)?
                    } else {
                        self.take()?.to_string()
                    };
                    text.push_str(&script(&arg, c == '^')?);
                }
                c if c.is_whitespace() => {
                    if !text.is_empty() && !text.ends_with(' ') {
                        text.push(' ');
                    }
                }
                c if c.is_control() => return None,
                _ => text.push(c),
            }
        }
        (depth == 0).then_some(text)
    }

    fn command(&mut self, text: &mut String, depth: usize) -> Option<()> {
        let len = self
            .rest
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .count();
        let (name, rest) = self.rest.split_at(len);
        self.rest = rest;
        match name {
            "" => match self.take()? {
                ',' | ';' | ' ' => text.push(' '),
                '\n' => {
                    if !text.ends_with(' ') {
                        text.push(' ');
                    }
                }
                c @ ('%' | '_' | '{' | '}' | '$' | '#') => text.push(c),
                _ => return None,
            },
            "text" | "mathrm" | "mathbf" => text.push_str(&self.group(depth)?),
            "sqrt" => text.push_str(&format!("√({})", self.group(depth)?)),
            "frac" | "dfrac" | "tfrac" => {
                let top = self.group(depth)?;
                let bottom = self.group(depth)?;
                if depth == 0 && self.rest.trim().is_empty() {
                    self.fraction = stack(text, &top, &bottom);
                }
                text.push_str(&format!("(({top}) / ({bottom}))"));
            }
            _ => text.push_str(symbol(name)?),
        }
        Some(())
    }
}

fn stack(prefix: &str, top: &str, bottom: &str) -> Option<String> {
    let width = top.width().max(bottom.width());
    if width == 0 || prefix.width() + width > 100 {
        return None;
    }
    let center = |s: &str| " ".repeat(prefix.width() + (width - s.width()) / 2) + s;
    Some(format!(
        "{}\n{prefix}{}\n{}",
        center(top),
        "─".repeat(width),
        center(bottom)
    ))
}

fn script(arg: &str, upper: bool) -> Option<String> {
    let (plain, mapped) = if upper {
        ("0123456789+-=()in", "⁰¹²³⁴⁵⁶⁷⁸⁹⁺⁻⁼⁽⁾ⁱⁿ")
    } else {
        (
            "0123456789+-=()aeihjklmnoprstuvx",
            "₀₁₂₃₄₅₆₇₈₉₊₋₌₍₎ₐₑᵢₕⱼₖₗₘₙₒₚᵣₛₜᵤᵥₓ",
        )
    };
    arg.chars()
        .map(|c| mapped.chars().nth(plain.find(c)?))
        .collect()
}

fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "Delta" => "Δ",
        "epsilon" => "ϵ",
        "theta" => "θ",
        "lambda" => "λ",
        "mu" => "μ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "phi" => "ϕ",
        "omega" => "ω",
        "tau" => "τ",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "infty" => "∞",
        "pm" => "±",
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "approx" => "≈",
        "neq" | "ne" => "≠",
        "geq" | "ge" => "≥",
        "leq" | "le" => "≤",
        "to" | "rightarrow" => "→",
        "in" => "∈",
        "partial" => "∂",
        "sin" => "sin",
        "cos" => "cos",
        "log" => "log",
        "ln" => "ln",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::super::IncrementalMarkdownState;

    fn render(s: &str) -> String {
        IncrementalMarkdownState::default()
            .build(s, 0, 0, true)
            .document
            .plain_text()
    }

    #[test]
    fn mixes_delimiters_and_preserves_prose() {
        assert_eq!(
            render(r"**Rate** \(x_1^2\) &amp; $\sqrt{y}$ or $$\pi \times 2$$."),
            "Rate x₁² & √(y) or π × 2."
        );
        assert_eq!(
            render(r"左 $\sum_{i=1}^n x_i$ and $x^{10}$!"),
            "左 ∑ᵢ₌₁ⁿ xᵢ and x¹⁰!"
        );
        assert_eq!(
            render(r"Price $5 to $20 and $x^2$."),
            "Price $5 to $20 and x²."
        );
        assert_eq!(render(r"\$x^2$"), "$x^2$");
    }

    #[test]
    fn dollars_in_shell_variables_and_prices_leave_following_math_alone() {
        assert_eq!(render(r"**$5** ($\sqrt{25}$)"), "$5 (√(25))");
        for shell in ["$HOME/$(pwd)", "$HOME/$?", "$PATH:$1", "$PWD/"] {
            assert_eq!(render(shell), shell);
        }
        assert_eq!(render(r"Use $HOME/bin:$PATH"), "Use $HOME/bin:$PATH");
        assert_eq!(render(r"Pay $5. Compute \(x^2\)."), "Pay $5. Compute x².");
        assert_eq!(render(r"\(a / \frac{b}{c}\)"), "a / ((b) / (c))");
    }

    #[test]
    fn operators_inside_math_are_not_markdown() {
        assert_eq!(
            render(r"**Before** \(a*b*c\) and $a*b*c$ *after*"),
            "Before a*b*c and a*b*c after"
        );
        assert_eq!(render(r"**$x^2$ and `$z^2$`** $y^2$"), "x² and $z^2$ y²");
    }

    #[test]
    fn escaped_dollars_are_not_closing_markers() {
        assert_eq!(render(r"$\text{Price: \$5}$"), "Price: $5");
    }

    #[test]
    fn quote_rails_stay_out_of_equations() {
        let text = render("> \\[\n> x^2\n> \\]\n> $y^2$");
        assert!(!text.contains('>'), "{text}");
        assert!(text.contains("x^2") && text.contains("y²"), "{text}");
    }

    #[test]
    fn literal_code_and_unknown_math_survive() {
        let code = r"$x^2$ \(\sqrt{x}\)";
        assert_eq!(render(&format!("`{code}`")), code);
        assert_eq!(render(&format!("```\n{code}\n```")).trim(), code);
        assert_eq!(render(&format!("    {code}")).trim(), code);
        for raw in [
            r"\[\unknown{x}\]",
            r"$\frac{a}$",
            r"$$x^{bad}$$",
            r"\(\sqrt{x\)",
            "$x^",
        ] {
            assert_eq!(render(raw), raw);
        }
        let deep = format!("${}x{}$", r"\sqrt{".repeat(32), "}".repeat(32));
        assert_eq!(render(&deep), deep);
        let long = format!("${}^2$", "x".repeat(4096));
        assert_eq!(render(&long), long);
    }
}
