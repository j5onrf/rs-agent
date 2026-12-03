use std::io::{self, Write};
use std::time::Instant;

#[derive(Debug, Default, Clone)]
pub struct UsageStats {
    pub prompt_tokens: usize,
    pub completion_tokens: usize,
    pub reasoning_tokens: usize,
    pub cached_tokens: usize,
    pub total_tokens: usize,
    pub predicted_tps: Option<f64>,
    pub decode_secs: Option<f64>,
    pub hit_length_limit: bool,
}

pub struct StreamRenderer {
    pub pad: bool,
    pub show_thinking: Option<bool>,
    pub thinking_started: bool,
    pub glyph_emitted: bool,
    pub answer_started: bool,
    pub bullet_started: bool,
    pub at_line_start: bool,
    pub think_col: usize,
    pub think_word_buf: String,
    pub avail_width: usize,
    pub thinking_chars: usize,
    pub answer_chars: usize,
    pub first_token_time: Option<Instant>,
    last_think_draw: Option<Instant>,
}

impl StreamRenderer {
    pub fn new(pad: bool) -> Self {
        let term_width = crossterm::terminal::size().map(|(w, _)| w as usize).unwrap_or(80);
        let avail_width = term_width.saturating_sub(4).max(20);

        Self {
            pad,
            show_thinking: crate::state::get_show_thinking_summaries(),
            thinking_started: false,
            glyph_emitted: false,
            answer_started: false,
            bullet_started: false,
            at_line_start: true,
            think_col: 0,
            think_word_buf: String::with_capacity(64),
            avail_width,
            thinking_chars: 0,
            answer_chars: 0,
            first_token_time: None,
            last_think_draw: None,
        }
    }

    fn flush_think_word(&mut self) {
        if self.think_word_buf.is_empty() {
            return;
        }

        let w_len = self.think_word_buf.chars().count();
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        if self.at_line_start {
            let clean = self.think_word_buf.trim_start();
            if clean.is_empty() {
                self.think_word_buf.clear();
                return;
            }
            let prefix = if self.show_thinking == Some(true) {
                if !self.glyph_emitted {
                    self.glyph_emitted = true;
                    "  \x1b[2;3m∴ "
                } else {
                    "    \x1b[2;3m"
                }
            } else if self.glyph_emitted {
                self.glyph_emitted = false;
                ""
            } else {
                "\x1b[2m│ \x1b[0m\x1b[2m"
            };
            let _ = write!(handle, "{}{}", prefix, clean);
            self.think_col = clean.chars().count();
            self.at_line_start = false;
        } else if self.think_col + w_len > self.avail_width {
            let clean = self.think_word_buf.trim_start();
            let prefix = if self.show_thinking == Some(true) { "    \x1b[2;3m" } else { "\x1b[2m│ \x1b[0m\x1b[2m" };
            let _ = write!(handle, "\x1b[0m\n{}{}", prefix, clean);
            self.think_col = clean.chars().count();
        } else {
            let _ = write!(handle, "{}", self.think_word_buf);
            self.think_col += w_len;
        }

        self.think_word_buf.clear();
    }

    /// Closes thinking block; emits spacer line only when pad is true
    pub fn close_thinking(&mut self) {
        if self.thinking_started && !self.answer_started {
            if self.show_thinking == Some(false) {
                let secs = self.first_token_time.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                println!("\r\x1b[2K  \x1b[2;3m∴ Thought for {:.1}s\x1b[0m", secs);
                if self.pad {
                    println!();
                }
                self.answer_started = true;
                self.at_line_start = true;
                let _ = io::stdout().flush();
                return;
            }
            self.flush_think_word();
            if !self.at_line_start {
                println!();
                self.at_line_start = true;
            }
            if self.pad {
                println!();
            }
            self.answer_started = true;
            let _ = io::stdout().flush();
        }
    }

    pub fn on_chunk(&mut self, chunk: &str, is_thinking: bool) {
        if chunk.is_empty() {
            return;
        }

        if self.first_token_time.is_none() {
            self.first_token_time = Some(Instant::now());
        }

        if is_thinking {
            self.thinking_chars += chunk.len();
            if !self.thinking_started {
                self.thinking_started = true;
                self.at_line_start = true;
                self.think_col = 0;
                if self.show_thinking == Some(false) {
                    self.last_think_draw = self.first_token_time;
                    print!("  \x1b[2;3m∴ Thinking…\x1b[0m");
                    let _ = io::stdout().flush();
                } else if self.show_thinking.is_none() {
                    self.glyph_emitted = true;
                    print!("\x1b[2m│ \x1b[0m\x1b[2m");
                    let _ = io::stdout().flush();
                }
            }

            if self.show_thinking == Some(false) {
                if self.last_think_draw.map(|t| t.elapsed().as_millis() >= 80).unwrap_or(true) {
                    let secs = self.first_token_time.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                    print!("\r\x1b[2K  \x1b[2;3m∴ Thinking… {:.1}s\x1b[0m", secs);
                    let _ = io::stdout().flush();
                    self.last_think_draw = Some(Instant::now());
                }
                return;
            }

            for ch in chunk.chars() {
                match ch {
                    '\r' => continue,
                    '\n' => {
                        self.flush_think_word();
                        let stdout = io::stdout();
                        let mut handle = stdout.lock();
                        if self.at_line_start {
                            if self.show_thinking == Some(true) {
                                if self.glyph_emitted {
                                    let _ = writeln!(handle);
                                }
                            } else if self.glyph_emitted {
                                self.glyph_emitted = false;
                                let _ = writeln!(handle, "\x1b[0m");
                            } else {
                                let _ = writeln!(handle, "\x1b[2m│\x1b[0m");
                            }
                        } else {
                            let _ = writeln!(handle, "\x1b[0m");
                            self.at_line_start = true;
                            self.think_col = 0;
                        }
                    }
                    ' ' | '\t' => {
                        self.think_word_buf.push(ch);
                        self.flush_think_word();
                    }
                    _ => {
                        self.think_word_buf.push(ch);
                        if self.think_word_buf.chars().count() >= self.avail_width {
                            self.flush_think_word();
                        }
                    }
                }
            }
            let _ = io::stdout().flush();
        } else {
            let clean = if !self.bullet_started {
                let trimmed = chunk.trim_start_matches('\n');
                if trimmed.is_empty() {
                    return;
                }
                trimmed
            } else {
                chunk
            };
            self.answer_chars += clean.len();

            // Transition from thinking to answer
            if self.thinking_started && !self.answer_started {
                self.close_thinking();
            }

            let stdout = io::stdout();
            let mut handle = stdout.lock();
            if !self.bullet_started {
                self.bullet_started = true;
                let _ = write!(handle, "  \x1b[1;36m●\x1b[0m \x1b[0m{}", clean);
            } else {
                let _ = write!(handle, "\x1b[0m{}", clean);
            }
            self.at_line_start = clean.ends_with('\n');
            let _ = handle.flush();
        }
    }

    pub fn finish(&mut self, stats: &UsageStats, prompt_chars: usize) {
        let _ = self.finish_with_print(stats, prompt_chars, true);
    }

    pub fn finish_with_print(&mut self, stats: &UsageStats, prompt_chars: usize, print_line: bool) -> String {
        self.close_thinking();

        let elapsed_gen = self.first_token_time.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.01).max(0.01);

        if !self.at_line_start {
            println!();
        }
        if self.pad {
            println!();
        }

        let in_tok = if stats.prompt_tokens > 0 { stats.prompt_tokens } else { (prompt_chars * 10) / 36 };

        let out_tok = if stats.completion_tokens > 0 {
            stats.completion_tokens
        } else {
            ((self.thinking_chars + self.answer_chars) * 10) / 36
        };

        let r_tok = if stats.reasoning_tokens > 0 { stats.reasoning_tokens } else { (self.thinking_chars * 10) / 36 };

        let mut parts = Vec::new();

        let in_s = if in_tok >= 1000 { format!("↑{:.1}k", in_tok as f64 / 1000.0) } else { format!("↑{}", in_tok) };

        let out_s =
            if out_tok >= 1000 { format!("↓{:.1}k", out_tok as f64 / 1000.0) } else { format!("↓{}", out_tok) };

        let mut tok_s = format!("{} {}", in_s, out_s);
        if r_tok > 0 {
            let r_s = if r_tok >= 1000 { format!("R{:.1}k", r_tok as f64 / 1000.0) } else { format!("R{}", r_tok) };
            tok_s.push_str(&format!(" {}", r_s));
        }
        parts.push(tok_s);

        if stats.cached_tokens > 0 && in_tok > 0 {
            let cch = ((stats.cached_tokens as f64 / in_tok as f64) * 100.0).round() as u32;
            parts.push(format!("CH{}%", cch));
        }

        let max_ctx = crate::config::get_max_tokens().max(1);
        let ctx_used = in_tok + out_tok;
        let ctx_pct = (ctx_used as f64 / max_ctx as f64) * 100.0;
        let max_ctx_s = if max_ctx >= 1_000_000 {
            format!("{:.1}M", max_ctx as f64 / 1_000_000.0)
        } else if max_ctx >= 1_000 {
            format!("{:.1}k", max_ctx as f64 / 1000.0)
        } else {
            format!("{}", max_ctx)
        };
        parts.push(format!("{:.1}%/{}", ctx_pct, max_ctx_s));

        let speed = stats.predicted_tps.unwrap_or(out_tok as f64 / elapsed_gen);
        parts.push(format!("{:.1}s @ {:.1} t/s", elapsed_gen, speed));

        let stat_line = parts.join(" · ");
        if print_line {
            println!("    \x1b[2m{}\x1b[0m\n", stat_line);
        }
        let _ = io::stdout().flush();
        stat_line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_leading_newline_before_bullet_does_not_count_answer_or_close_thinking() {
        let mut r = StreamRenderer::new(true);
        r.thinking_started = true;
        r.on_chunk("\n\n", false);
        assert_eq!(r.answer_chars, 0);
        assert!(!r.bullet_started);
        assert!(!r.answer_started);
    }

    #[test]
    fn test_leading_thinking_whitespace_defers_glyph() {
        let mut r = StreamRenderer::new(true);
        r.show_thinking = Some(true);
        r.on_chunk("\n  ", true);
        assert!(!r.glyph_emitted);
        r.on_chunk("step ", true);
        assert!(r.glyph_emitted);
    }
}
