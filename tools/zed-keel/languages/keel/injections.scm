((line_comment) @injection.content
  (#set! injection.language "comment"))

((block_comment) @injection.content
  (#set! injection.language "comment"))

((sql_literal
  (raw_string_content) @injection.content)
  (#set! injection.language "sql")
  (#set! injection.combined))
