/// The body of a `batch` or `transaction` that is written step by step.
#[derive(Default)]
pub struct Block {
    lines: Vec<String>,
    /// Which lines stage a write that is not undone.
    writes: Vec<usize>,
}

impl Block {
    /// A step that stages nothing.
    pub fn read(&mut self, line: String) {
        self.lines.push(line);
    }

    pub fn write(&mut self, line: String) {
        self.writes.push(self.lines.len());
        self.lines.push(line);
    }

    /// Undo every write after the first `kept`, then go on with `line`.
    pub fn rescue(&mut self, kept: usize, line: &str) {
        let undone = self.writes.drain(kept..).next().unwrap_or(self.lines.len());
        let end = format!("raise(\"undo\")\n}} rescue {{\n{line}\n}}");
        self.lines.push(end);
        self.lines[undone].insert_str(0, "try {\n");
    }

    pub fn script(self, kind: &str, end: &str) -> String {
        format!("{kind} {{\n{}\n{end}\n}}", self.lines.join("\n"))
    }
}
