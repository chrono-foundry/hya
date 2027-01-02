pub(crate) fn trunc_window(s: &str, head: usize, tail: usize) -> String {
    let (max, n) = (head + tail, s.chars().count());
    if n <= max {
        return s.to_owned();
    }
    format!(
        "{}\n… [{} chars omitted] …\n{}",
        s.chars().take(head).collect::<String>(),
        n - max,
        s.chars().skip(n - tail).collect::<String>()
    )
}
