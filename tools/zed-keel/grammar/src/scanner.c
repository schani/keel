#include "tree_sitter/parser.h"
#include <stdbool.h>
#include <wctype.h>

enum TokenType {
  BLOCK_COMMENT,
  SQL_STRING_START,
  RAW_STRING_START,
  RAW_STRING_CONTENT,
  RAW_STRING_END,
  STRING_CONTENT,
  INTERP_START,
  ERROR_SENTINEL,
};

static inline bool is_ident_start(int32_t c) {
  return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_';
}

void *tree_sitter_keel_external_scanner_create(void) {
  return NULL;
}

void tree_sitter_keel_external_scanner_destroy(void *payload) {
  (void)payload;
}

unsigned tree_sitter_keel_external_scanner_serialize(void *payload, char *buffer) {
  (void)payload;
  (void)buffer;
  return 0;
}

void tree_sitter_keel_external_scanner_deserialize(
    void *payload, const char *buffer, unsigned length) {
  (void)payload;
  (void)buffer;
  (void)length;
}

static bool scan_brace_or_interp(
    TSLexer *lexer, const bool *valid_symbols, enum TokenType content_tok) {
  lexer->advance(lexer, false);
  lexer->mark_end(lexer);

  if (valid_symbols[INTERP_START] && is_ident_start(lexer->lookahead)) {
    while (!lexer->eof(lexer)) {
      int32_t c = lexer->lookahead;
      if (c == '}') {
        lexer->result_symbol = INTERP_START;
        return true;
      }
      if (c == '"' || c == '\n' || c == '\\') {
        break;
      }
      lexer->advance(lexer, false);
    }
  }

  if (valid_symbols[content_tok]) {
    lexer->result_symbol = content_tok;
    return true;
  }
  return false;
}

static bool scan_raw_string_body(TSLexer *lexer, const bool *valid_symbols) {
  if (lexer->eof(lexer)) {
    return false;
  }

  if (lexer->lookahead == '{') {
    return scan_brace_or_interp(lexer, valid_symbols, RAW_STRING_CONTENT);
  }

  if (lexer->lookahead == '"') {
    lexer->advance(lexer, false);
    lexer->mark_end(lexer);
    if (lexer->lookahead == '"') {
      lexer->advance(lexer, false);
      lexer->mark_end(lexer);
      if (lexer->lookahead == '"') {
        lexer->advance(lexer, false);
        if (valid_symbols[RAW_STRING_END]) {
          lexer->mark_end(lexer);
          lexer->result_symbol = RAW_STRING_END;
          return true;
        }
        return false;
      }
    }
    if (valid_symbols[RAW_STRING_CONTENT]) {
      lexer->result_symbol = RAW_STRING_CONTENT;
      return true;
    }
    return false;
  }

  if (!valid_symbols[RAW_STRING_CONTENT]) {
    return false;
  }

  bool has_content = false;
  while (!lexer->eof(lexer)) {
    int32_t c = lexer->lookahead;
    if (c == '"' || c == '{') {
      break;
    }
    lexer->advance(lexer, false);
    has_content = true;
  }

  if (has_content) {
    lexer->mark_end(lexer);
    lexer->result_symbol = RAW_STRING_CONTENT;
    return true;
  }
  return false;
}

static bool scan_string_body(TSLexer *lexer, const bool *valid_symbols) {
  if (lexer->eof(lexer)) {
    return false;
  }

  if (lexer->lookahead == '"' || lexer->lookahead == '\\') {
    return false;
  }

  if (lexer->lookahead == '{') {
    return scan_brace_or_interp(lexer, valid_symbols, STRING_CONTENT);
  }

  if (!valid_symbols[STRING_CONTENT]) {
    return false;
  }

  bool has_content = false;
  while (!lexer->eof(lexer)) {
    int32_t c = lexer->lookahead;
    if (c == '"' || c == '\\' || c == '{') {
      break;
    }
    lexer->advance(lexer, false);
    has_content = true;
  }

  if (has_content) {
    lexer->mark_end(lexer);
    lexer->result_symbol = STRING_CONTENT;
    return true;
  }

  return false;
}

bool tree_sitter_keel_external_scanner_scan(
    void *payload, TSLexer *lexer, const bool *valid_symbols) {
  (void)payload;

  if (valid_symbols[ERROR_SENTINEL]) {
    return false;
  }

  if (valid_symbols[RAW_STRING_CONTENT] || valid_symbols[RAW_STRING_END]) {
    return scan_raw_string_body(lexer, valid_symbols);
  }

  if (valid_symbols[STRING_CONTENT] || valid_symbols[INTERP_START]) {
    return scan_string_body(lexer, valid_symbols);
  }

  while (iswspace(lexer->lookahead)) {
    lexer->advance(lexer, true);
  }

  if (valid_symbols[BLOCK_COMMENT] && lexer->lookahead == '/') {
    lexer->advance(lexer, false);
    if (lexer->lookahead == '*') {
      lexer->advance(lexer, false);
      int depth = 1;
      while (!lexer->eof(lexer) && depth > 0) {
        if (lexer->lookahead == '/') {
          lexer->advance(lexer, false);
          if (lexer->lookahead == '*') {
            lexer->advance(lexer, false);
            depth++;
          }
        } else if (lexer->lookahead == '*') {
          lexer->advance(lexer, false);
          if (lexer->lookahead == '/') {
            lexer->advance(lexer, false);
            depth--;
          }
        } else {
          lexer->advance(lexer, false);
        }
      }
      lexer->mark_end(lexer);
      lexer->result_symbol = BLOCK_COMMENT;
      return true;
    }
    return false;
  }

  if (valid_symbols[SQL_STRING_START] && lexer->lookahead == 's') {
    lexer->advance(lexer, false);
    if (lexer->lookahead == 'q') {
      lexer->advance(lexer, false);
      if (lexer->lookahead == 'l') {
        lexer->advance(lexer, false);
        if (lexer->lookahead == '"') {
          lexer->advance(lexer, false);
          if (lexer->lookahead == '"') {
            lexer->advance(lexer, false);
            if (lexer->lookahead == '"') {
              lexer->advance(lexer, false);
              lexer->mark_end(lexer);
              lexer->result_symbol = SQL_STRING_START;
              return true;
            }
          }
        }
      }
    }
    return false;
  }

  if (valid_symbols[RAW_STRING_START] && lexer->lookahead == '"') {
    lexer->advance(lexer, false);
    if (lexer->lookahead == '"') {
      lexer->advance(lexer, false);
      if (lexer->lookahead == '"') {
        lexer->advance(lexer, false);
        lexer->mark_end(lexer);
        lexer->result_symbol = RAW_STRING_START;
        return true;
      }
    }
    return false;
  }

  return false;
}
