# Quick acknowledgement and burst merging — design

Approved by Konrad, 2026-12-04 (in conversation). Small change; short design.

## Why
When Konrad writes to a bot (busy or idle) he wants immediate proof the message landed and was understood, like Grok/ChatGPT. And two or three short lines sent in a row currently cost two or three full bot turns (or steers), each re-reading the bot's whole context, while the later lines only continue the first.

## Goals
1. Instant, model-free status on every sent message: "Received → added to <bot>'s current work" (steered) or "Queued · starts after its current step", with elapsed time.
2. A one-sentence acknowledgement within ~2–5 s, written by the **same model/program the bot runs** (Codex, Claude Code…), in a separate throwaway session that sees **only the new message(s) plus the three messages before them** and the bot's current status — never the bot's full context. The sentence states what is going to happen, e.g. "I'll add the Homebrew step to the release, after the signing finishes."
3. The sentence is forwarded to the bot together with the message, framed as *what Konrad was told*, not as an instruction; the bot keeps the final say and says so in its reply if it disagrees.
4. Burst merging: lines sent in a burst are held until ~2 s after Konrad stops typing, then go as **one** prompt (or one steer) with **one** acknowledgement. When the bot is busy, everything that piled up goes in as one.

## Non-goals
- No new model provider or API key; no separate small model (Konrad chose the bot's own model).
- The quick session never answers the question itself and uses no tools.
- No change to how the bot's real turn runs other than receiving merged text + the acknowledgement line.

## Anti-goals (failure even if it works)
- Messages lost, reordered, or sent twice by the merge.
- The acknowledgement contradicting what the bot then does, presented as fact.
- Popups/modal errors: an acknowledgement failure is silent (status line stays; no sentence).
- Noticeable delay before a bot starts when Konrad has clearly finished (the hold ends as soon as he stops typing; Enter on an empty composer or a send button press after the burst may end it immediately — builder's call).

## Rules
- Skip the acknowledgement for trivial messages ("ok", "thanks", single emoji/word) — status only.
- Images/files in a burst stay as attachments of the merged prompt, in order; text joined with line breaks.
- Cheap: acknowledgement session gets ≤ 3 prior messages, a short fixed prompt, no tools, a hard timeout (~15 s); results cached per message id; one acknowledgement per burst.
- Works on Mac app first; the iPhone app shows the same status/sentence from the server where it already mirrors messages (builder decides whether phone needs work now).

## Approaches considered
- **Separate small model via API** — cheapest per call but needs keys/providers SwarmHub doesn't have; voice differs from the bot. Rejected by Konrad.
- **Main bot writes the one-liner first (Grok Bot style)** — needs a full bot turn, wakes the whole context; defeats the token goal.
- **Chosen: same program, throwaway minimal-context session** (Konrad's proposal) + app-side status + debounce merging.

## Left to the builder
Exact hold duration and typing signal; where the throwaway session runs (workspace server spawning the bot's CLI one-shot, e.g. `codex exec`/`claude -p` with no tools, vs. existing agent plumbing); prompt wording; storage of the acknowledgement on the message (metadata) and how it's shown in the transcript; metrics to confirm token savings.
