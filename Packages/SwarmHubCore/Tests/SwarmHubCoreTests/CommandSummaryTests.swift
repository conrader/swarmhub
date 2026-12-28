import Foundation
import Testing
@testable import SwarmHubCore

/// The server's tests in `command_summary.rs` read the same commands.
@Test(arguments: [
    ("cargo test", "Running cargo test"),
    ("cd HerdrWorkspace && cargo test --workspace -p herdr 2>&1 | tail -50", "Running cargo test"),
    ("npm --prefix web run dev", "Running npm run dev"),
    ("ssh -o BatchMode=yes mini-m4 'cd ~/app && ./scripts/release-preflight.sh --fast'", "Running release-preflight.sh on mini-m4"),
    (#"ssh -o BatchMode=yes -p 2222 deploy@serwerdmt "set -euo pipefail; export CI=1; cargo test --all""#, "Running cargo test on serwerdmt"),
    (#"ssh -oBatchMode=yes mini-m4 bash -lc '"cd /srv && make -C app release"'"#, "Running make release on mini-m4"),
    ("ssh -o BatchMode=yes mini-m4", "Running a command on mini-m4"),
    ("ssh mini-m4 very-long-comm…", "Running very-long-comm… on mini-m4"),
    ("ssh -NL 8080:localhost:80 mini-m4", "Running an SSH tunnel to mini-m4"),
    ("nohup bash scripts/watch-ci.sh 42 > /tmp/ci.log 2>&1 &", "Running watch-ci.sh 42"),
    ("caffeinate -i timeout -k 5 600 ./deploy.sh staging", "Running deploy.sh staging"),
    ("python3 -m http.server 8000", "Running http.server 8000"),
    ("python3 -u tools/report.py --all", "Running report.py"),
    ("tail -n 50 -f logs/app.log", "Running tail app.log"),
    ("(cd web && npm run dev) &", "Running npm run dev"),
    ("cargo build --release && cargo test", "Running cargo build and cargo test"),
    ("cargo build; cargo test; ./pack.sh", "Running cargo build, cargo test and 1 more"),
    ("ssh a make && ssh b make", "Running make on a and make on b"),
    ("while ! curl -sf 'http://me:secret@localhost:3000/health?key=1'; do sleep 2; done", "Running curl localhost:3000/health"),
    ("sleep 300; gh run view 123 --log", "Running gh run view 123"),
    ("echo '{}' | node scripts/import.js", "Running import.js"),
    ("sleep 600", "Running sleep 600"),
    ("$RUNNER --all", "Running a script")
])
func aCommandIsToldByWhatItDoes(command: String, told: String) {
    #expect(CommandSummary.text(for: command) == told)
}

@Test func linesBeforeTheWorkAndHereDocumentsAreLeftOut() {
    let script = "set -euo pipefail\nexport TOKEN=s3cret PATH\n# build it\ncd ~/app\nOUT=$(mktemp -d) cargo build \\\n  --release\n"
    #expect(CommandSummary.text(for: script) == "Running cargo build")
    // As an older server sends it, on one line.
    #expect(CommandSummary.text(for: "set -e export A=1 cd app npm run dev") == "Running npm run dev")
    #expect(CommandSummary.text(for: "python3 - <<'EOF'\nimport os; os.system('make')\nEOF\ncargo test") == "Running a python3 script and cargo test")
    #expect(CommandSummary.text(for: "python3 - <<'EOF' import os; os.system('make') EOF") == "Running a python3 script")
    #expect(CommandSummary.text(for: "ssh mini-m4 'bash -s' <<EOF\nmake\nEOF") == "Running a shell script on mini-m4")
}

@Test func theLabelPrefersTheServersWords() {
    #expect(CommandSummary.label(" Check the release ", command: "make") == "Check the release")
    #expect(CommandSummary.label(nil, command: "cd app && make") == "Running make" && CommandSummary.label("", command: "make") == "Running make")
    #expect(CommandSummary.label(nil, command: "# only a note") == "# only a note", "better than nothing")
    #expect(CommandSummary.label(nil, command: "") == nil && CommandSummary.text(for: "  \n") == nil)
}

@Test(arguments: ["ssh", "ssh -o", "cd", "bash -c", "timeout", "'", "\"$(", "a <<", "x=(", "`", "\\", "é -é", "python3 -m", "| |", "-"])
func unfinishedTextIsReadWithoutACrash(command: String) {
    _ = CommandSummary.text(for: command)
}
