gpui: `TextStyle` and `TextRun` have a new `letter_spacing` field. Code that
names every field in a literal or pattern must add it: use
`letter_spacing: Pixels::ZERO` to keep text unspaced, or end the literal with
`..Default::default()`.
