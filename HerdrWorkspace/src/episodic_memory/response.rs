use super::{RESPONSE_CAP, SearchCommand, ranking, search::{SearchResponse, extract_snippet, tokenize_query}};

impl SearchResponse {
    /// Measure exactly what the client serializes, including MCP's second JSON
    /// string encoding. Reserve one character for the line delimiter (not JSON).
    fn render(&self, cmd: &SearchCommand) -> Result<(String, usize), String> {
        let encode_error = |_| "Failed to serialize search response.".to_owned();
        let text = serde_json::to_string(self).map_err(encode_error)?;
        let chars = match cmd.mcp_frame_chars {
            Some(frame) => {
                let escaped = serde_json::to_string(&text).map_err(encode_error)?;
                frame.saturating_add(escaped.chars().count() - 2)
            }
            None => text.chars().count(),
        };
        Ok((text, chars))
    }

    /// Keep a useful window around the match for as many ranked hits as will
    /// fit. Always re-extract from the original, never slice serialized JSON.
    pub(super) fn serialize_bounded(&mut self, cmd: &SearchCommand) -> Result<(String, usize), String> {
        let cap = cmd.max_chars.min(RESPONSE_CAP - 1);
        // Centered on "the", the window shows the start of the text and not what was asked for.
        let tokens = ranking::content_words(&tokenize_query(&cmd.query));
        let bodies: Vec<_> = self.hits.iter_mut()
            .map(|hit| std::mem::take(&mut hit.snippet)).collect();
        let window = |response: &mut Self, size: usize| {
            for (hit, body) in response.hits.iter_mut().zip(&bodies) {
                let focus = if body.starts_with("Reply:") { &[][..] } else { &tokens };
                hit.snippet = extract_snippet(body, focus, size);
            }
        };
        let mut low = 96;
        window(self, low);
        while self.render(cmd)?.1 > cap {
            if self.hits.pop().is_none() {
                // Very small caller budgets can be smaller than the full explanatory note.
                self.meta.conflict_rule = "Canonical notes and live state ALWAYS win.";
                let result = self.render(cmd)?;
                if result.1 <= cap {
                    return Ok(result);
                }
                // A long RPC id may leave less than the minimum metadata budget.
                let text = r#"{"hits":[],"meta":{"conflict_rule":"Canonical notes and live state ALWAYS win.","truncated":true}}"#.to_owned();
                let chars = cmd.mcp_frame_chars.map_or(text.chars().count(), |frame| {
                    frame.saturating_add(serde_json::json!(text).to_string().chars().count() - 2)
                });
                return if chars <= cap { Ok((text, chars)) } else { Err("Search metadata exceeds budget.".into()) };
            }
        }
        let mut high = bodies.iter().take(self.hits.len()).map(|s| s.chars().count())
            .max().unwrap_or(0).min(cap);
        while low < high {
            let mid = (low + high).div_ceil(2);
            window(self, mid);
            if self.render(cmd)?.1 <= cap {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        window(self, low);
        self.render(cmd)
    }
}
