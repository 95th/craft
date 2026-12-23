pub struct SourceLines {
    lines: Vec<usize>,
}

impl SourceLines {
    pub fn new(source: &str) -> Self {
        let mut lines = Vec::new();
        let mut i = 0;
        for line in source.split('\n') {
            lines.push(i);
            i += line.len() + 1;
        }
        Self { lines }
    }

    pub fn line_col(&self, offset: usize) -> (usize, usize) {
        let line = self.line(offset);
        let col = offset - self.lines[line];
        (line, col)
    }

    pub fn line(&self, offset: usize) -> usize {
        match self.lines.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i - 1,
        }
    }
}
