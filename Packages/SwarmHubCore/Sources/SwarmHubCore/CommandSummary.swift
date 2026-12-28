import Foundation

/// What a background shell command does, in a few words (#todo-7026): "Running release-preflight.sh on mini-m4" for
/// `ssh -o BatchMode=yes mini-m4 'cd ~/app && ./release-preflight.sh'`.
///
/// The server says it itself (`command_summary.rs`). This is for a server older than that, and reads a command the same
/// way: keep the two and their tests alike.
public enum CommandSummary {
    /// What a person reads for a command: the server's words, else what the command says, else the command as it is.
    /// Nil when nothing is known of it.
    public static func label(_ summary: String?, command: String) -> String? {
        func words(_ text: String) -> String? {
            let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
            return text.isEmpty ? nil : text
        }
        return summary.flatMap(words) ?? text(for: command) ?? words(command)
    }

    /// Nil when the command is empty or only a comment.
    public static func text(for command: String) -> String? {
        let command = String(command.prefix(readCharacters))
        var actions: [Action] = []
        if !collect(command, host: nil, depth: 0, into: &actions) {
            // Nothing but preparations, such as `sleep 600`.
            guard let words = ShellReader.commands(in: command).first?.words, let program = words.first else { return nil }
            actions.append(Action(what: describe(base(program), words.dropFirst()), host: nil))
        }
        guard let first = actions.first else { return nil }
        let host = first.host
        let shared = actions.allSatisfy { $0.host == host }
        let shown = actions.prefix(2).map { action -> String in
            guard !shared, let host = action.host else { return action.what }
            return "\(action.what) on \(host)"
        }
        let more = actions.count - shown.count
        let work = more == 0 ? shown.joined(separator: " and ") : shown.joined(separator: ", ") + " and \(more) more"
        if shared, let host { return "Running \(work) on \(host)" }
        return "Running \(work)"
    }

    // MARK: - Reading

    private struct Action: Equatable {
        let what: String
        let host: String?
    }

    private typealias Words = ArraySlice<String>

    private static let readCharacters = 4_000
    private static let wordCharacters = 60
    private static let programCharacters = 70
    /// Scripts inside scripts: `ssh host "bash -c '…'"`.
    private static let deepest = 4

    /// Options of ssh that take a value.
    private static let sshValued = "BbcDEeFIiJLlmOoPpQRSWw"
    private static let longValued: Set<String> = [
        "--prefix", "--cwd", "--dir", "--filter", "--manifest-path", "--project-directory", "--repo", "--sdk", "--with"
    ]
    /// Nobody waits for these: they prepare, print or close a block.
    private static let aside: Set<String> = [
        "echo", "printf", "sleep", "true", "false", ":", "mkdir", "trap", "umask", "ulimit", "unset", "wait", "exit", "return",
        "break", "continue", "done", "fi", "esac", "}", "[", "[[", "test", "shopt", "popd", "read", "for", "case", "select",
        "function", "kill", "date", "disown", "type", "which", "hash", "clear", "alias"
    ]
    /// Programs that only start another one, with their options that take a value. Sshpass takes a password.
    private static let wrappers: [String: String] = [
        "nohup": "", "setsid": "", "time": "", "builtin": "", "xcrun": "", "exec": "a", "sudo": "CTghpu", "env": "CSu",
        "nice": "n", "ionice": "n", "caffeinate": "tw", "stdbuf": "eio", "sshpass": "dfp", "npx": "p", "bunx": "p", "uvx": "p"
    ]
    /// These make a word hard to read in a sentence.
    private static let odd = CharacterSet(charactersIn: "$`=(){}<>\"'*\\").union(.whitespacesAndNewlines).union(.controlCharacters)
    private static let interpreters: Set<String> = ["node", "ruby", "perl", "osascript", "tsx", "ts-node"]
    /// Options that take a value and can stand before a program's first plain word.
    private static let leadingValued: [String: String] = [
        "tail": "nc", "head": "nc", "git": "Cc", "make": "Cfj", "gmake": "Cfj", "gh": "R", "docker": "Hc", "kubectl": "n",
        "helm": "n", "curl": "HXdomuAbeTw"
    ]

    /// Adds what `script` does. False when it does nothing worth a word.
    private static func collect(_ script: String, host: String?, depth: Int, into out: inout [Action]) -> Bool {
        guard depth <= deepest else { return false }
        var any = false, told = false
        // The start of a pipeline says what it does, unless that only prints something.
        for command in ShellReader.commands(in: script) where !(command.piped && told) {
            told = act(command.words[...], host: host, depth: depth, into: &out)
            any = any || told
        }
        return any
    }

    private static func add(_ what: String, host: String?, to out: inout [Action]) -> Bool {
        let action = Action(what: what, host: host)
        if !out.contains(action) { out.append(action) }
        return true
    }

    /// One simple command. Words that only stand before another command go first. An older server sends a list on one
    /// line, without its line breaks (`set -e cd app npm test`), so `cd` and the like take just their own words with them.
    private static func act(_ command: Words, host: String?, depth: Int, into out: inout [Action]) -> Bool {
        var words = command
        while let first = words.first {
            let rest = words.dropFirst()
            if isAssignment(first) { words = rest; continue }
            let name = base(first)
            if let valued = wrappers[name] { words = afterOptions(rest, valued: valued); continue }
            switch name {
            case "do", "then", "else", "elif", "if", "while", "until", "{", "!":
                words = rest
            case "cd", "pushd", "source", ".":
                words = rest.dropFirst()
            case "timeout", "gtimeout":
                words = afterOptions(rest, valued: "ks").dropFirst()
            case "set":
                words = rest.drop { $0.hasPrefix("-") || $0.hasPrefix("+") || $0 == "pipefail" }
            case "export", "local", "declare", "readonly":
                words = rest.drop { word in
                    word.hasPrefix("-") || isAssignment(word)
                        || word.allSatisfy { $0 == "_" || ($0.isASCII && ($0.isUppercase || $0.isNumber)) }
                }
            case "command":
                if rest.first == "-v" || rest.first == "-V" { return false }
                words = rest
            case "uv" where rest.first == "run", "poetry" where rest.first == "run", "pipenv" where rest.first == "run":
                words = afterOptions(rest.dropFirst(), valued: "p")
            case "ssh":
                return remote(rest, depth: depth, into: &out)
            case "bash", "sh", "zsh", "dash", "ksh", "fish":
                let script = afterOptions(rest, valued: "oO")
                guard let text = script.first else { return add("a shell script", host: host, to: &out) }
                if rest[..<script.startIndex].contains(where: { $0.hasPrefix("-") && !$0.hasPrefix("--") && $0.contains("c") }) {
                    return collect(text, host: host, depth: depth + 1, into: &out)
                }
                words = script
            case _ where name.hasPrefix("python") || interpreters.contains(name):
                let script = afterOptions(rest, valued: "WXrI")
                let options = rest[..<script.startIndex]
                let inline = options.contains { !$0.hasPrefix("--") && ($0.hasSuffix("c") || $0.hasSuffix("e")) }
                if script.isEmpty || script.first == "-" || (inline && options.last != "-m") {
                    return add("a \(name) script", host: host, to: &out)
                }
                // `python3 -m http.server`: the module is the program.
                words = script
            default:
                return aside.contains(name) ? false : add(describe(name, rest), host: host, to: &out)
            }
        }
        return false
    }

    /// `ssh [options] [user@]host [command]`. The command goes to a shell there, so it is read once more.
    private static func remote(_ rest: Words, depth: Int, into out: inout [Action]) -> Bool {
        let target = afterOptions(rest, valued: sshValued)
        guard let address = target.first else { return add("ssh", host: nil, to: &out) }
        let host = address.split(separator: "@").last.map(String.init) ?? address
        let script = afterOptions(target.dropFirst(), valued: sshValued).joined(separator: " ")
        let forwards = rest[..<target.startIndex].contains { $0.hasPrefix("-") && $0.count < 6 && $0.contains("N") }
        if forwards, script.isEmpty { return add("an SSH tunnel to \(host)", host: nil, to: &out) }
        return collect(script, host: host, depth: depth + 1, into: &out) || add("a command", host: host, to: &out)
    }

    /// The program and the plain words up to its next option: "cargo test", "npm run build", "deploy.sh staging".
    private static func describe(_ name: String, _ rest: Words) -> String {
        guard var what = plain(name) else { return "a script" }
        let words = afterOptions(rest, valued: leadingValued[name] ?? "").prefix { !$0.hasPrefix("-") }
        // `cargo +nightly test`
        for word in words.filter({ !$0.hasPrefix("+") }).compactMap(plain).prefix(3) {
            if what.count + word.count >= programCharacters { break }
            what += " " + word
        }
        return what
    }

    /// What follows the options. As getopt reads them: a letter of `valued` takes the rest of its word for a value, or
    /// the next word when nothing is left.
    private static func afterOptions(_ words: Words, valued: String) -> Words {
        var words = words
        while let word = words.first, word.count > 1, word.hasPrefix("-") {
            words = words.dropFirst()
            if word == "--" { break }
            let letters = word.dropFirst()
            var takesNext = longValued.contains(word)
            if !letters.hasPrefix("-"), let valuedAt = letters.firstIndex(where: { valued.contains($0) }) {
                takesNext = letters.index(after: valuedAt) == letters.endIndex
            }
            if takesNext { words = words.dropFirst() }
        }
        return words
    }

    private static func isAssignment(_ word: String) -> Bool {
        guard let equals = word.firstIndex(of: "="), let first = word.first, first == "_" || (first.isASCII && first.isLetter) else { return false }
        return word[..<equals].allSatisfy { $0 == "_" || ($0.isASCII && ($0.isLetter || $0.isNumber)) }
    }

    /// The last part of a path.
    private static func base(_ path: String) -> String {
        path.split(separator: "/").last.map(String.init) ?? path
    }

    /// A word that reads well in a sentence. An address keeps neither its sign-in nor its query.
    private static func plain(_ text: String) -> String? {
        var word = base(text)
        if let scheme = text.range(of: "://") {
            let address = text[scheme.upperBound...].prefix { $0 != "?" && $0 != "#" }
            word = address.split(separator: "@").last.map(String.init) ?? ""
            while word.hasSuffix("/") { word.removeLast() }
        }
        guard word.count <= wordCharacters, word.contains(where: { $0.isLetter || $0.isNumber }),
              word.rangeOfCharacter(from: odd) == nil else { return nil }
        return word
    }
}

/// Splits a script into its simple commands, without comments, redirections and here-documents.
private struct ShellReader {
    struct Command {
        let words: [String]
        /// It reads what the command before it prints.
        let piped: Bool
    }

    static func commands(in script: String) -> [Command] {
        // One line break is one character here, also `\r\n`.
        var reader = ShellReader(text: Array(script.replacingOccurrences(of: "\r\n", with: "\n")))
        reader.read()
        return reader.commands
    }

    private let text: [Character]
    private var at = 0
    private var commands: [Command] = []
    private var words: [String] = []
    /// The word being read. An empty one is `''`.
    private var word: String?
    private var piped = false
    /// The next word belongs to a redirection.
    private var target = false
    private var heredoc = false
    /// The word that ends the here-document which starts on the next line.
    private var body: String?

    private init(text: [Character]) { self.text = text }

    private var peek: Character? { at < text.count ? text[at] : nil }

    private mutating func next() -> Character? {
        guard at < text.count else { return nil }
        defer { at += 1 }
        return text[at]
    }

    @discardableResult private mutating func take(_ character: Character) -> Bool {
        guard peek == character else { return false }
        at += 1
        return true
    }

    /// Everything up to `end`, which is left out.
    private mutating func upTo(_ end: Character) -> String {
        var found = ""
        while let character = next(), character != end { found.append(character) }
        return found
    }

    private mutating func add(_ text: String) { word = (word ?? "") + text }

    private mutating func read() {
        let oneLine = !text.contains("\n")
        while let character = next() {
            switch character {
            case "\\":
                if let escaped = next(), escaped != "\n" { add(String(escaped)) }
            case "'":
                add(upTo("'"))
            case "\"":
                quoted()
            case "`":
                add("`" + upTo("`") + "`")
            case "$" where peek == "(":
                add("$")
                nested()
            case "#" where word == nil:
                while let character = peek, character != "\n" { at += 1 }
            case "<", ">":
                redirect(character)
            case "&" where peek == ">":
                at += 1
                redirect(">")
            case "&":
                take("&")
                endCommand()
            case "|":
                let pipe = !take("|")
                take("&")
                endCommand(pipe: pipe)
            case "(" where word?.hasSuffix("=") == true:
                // `names=(a b)`
                add("(" + upTo(")") + ")")
            case ";", "(", ")":
                endCommand()
            case "\n":
                endCommand()
                if let end = body {
                    body = nil
                    while peek != nil, upTo("\n").trimmingCharacters(in: .whitespaces) != end {}
                }
            case _ where character.isWhitespace:
                endWord()
            default:
                add(String(character))
            }
            // Its line breaks are lost: what follows is the document.
            if oneLine, body != nil { break }
        }
        endCommand()
    }

    private mutating func endWord() {
        guard let word else { return }
        self.word = nil
        if !target {
            words.append(word)
        } else if heredoc {
            body = word
        }
        target = false
        heredoc = false
    }

    private mutating func endCommand(pipe: Bool = false) {
        endWord()
        target = false
        heredoc = false
        guard !words.isEmpty else { return }
        commands.append(Command(words: words, piped: piped))
        words = []
        piped = pipe
    }

    private mutating func quoted() {
        add("")
        while let character = next() {
            switch character {
            case "\"":
                return
            case "\\":
                guard let escaped = next() else { return }
                if escaped == "\n" { continue }
                add("\"\\$`".contains(escaped) ? String(escaped) : "\\" + String(escaped))
            case "$" where peek == "(":
                add("$")
                nested()
            default:
                add(String(character))
            }
        }
    }

    /// `$(…)`, kept as it stands.
    private mutating func nested() {
        var depth = 0
        while let character = next() {
            add(String(character))
            if character == "(" { depth += 1 }
            if character == ")" {
                depth -= 1
                if depth == 0 { return }
            }
        }
    }

    private mutating func redirect(_ first: Character) {
        // `2>`: the number is no argument.
        if let number = word, !number.isEmpty, number.allSatisfy({ $0.isASCII && $0.isNumber }) { word = nil }
        endWord()
        var sign = String(first)
        while let character = peek, "<>&|".contains(character) {
            sign.append(character)
            at += 1
        }
        if sign == "<<" {
            heredoc = true
            take("-")
        }
        target = true
        // `<(…)`
        if peek == "(" { nested() }
    }
}
