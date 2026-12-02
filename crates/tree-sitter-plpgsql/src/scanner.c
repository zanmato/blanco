#include "tree_sitter/parser.h"
#include <stdbool.h>
#include <stddef.h>

enum Token { BLOCK_COMMENT, DOLLAR_STRING };

void *tree_sitter_plpgsql_external_scanner_create(void) { return NULL; }
void tree_sitter_plpgsql_external_scanner_destroy(void *payload) { (void)payload; }
unsigned tree_sitter_plpgsql_external_scanner_serialize(void *payload, char *buffer) {
    (void)payload;
    (void)buffer;
    return 0;
}
void tree_sitter_plpgsql_external_scanner_deserialize(void *payload, const char *buffer, unsigned length) {
    (void)payload;
    (void)buffer;
    (void)length;
}

static bool tag_start(int32_t c) {
    return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_' || c >= 128;
}

bool tree_sitter_plpgsql_external_scanner_scan(void *payload, TSLexer *lexer, const bool *valid) {
    (void)payload;
    while (lexer->lookahead == ' ' || lexer->lookahead == '\t' ||
           lexer->lookahead == '\n' || lexer->lookahead == '\r' ||
           lexer->lookahead == '\f') lexer->advance(lexer, true);
    if (valid[BLOCK_COMMENT] && lexer->lookahead == '/') {
        lexer->advance(lexer, false);
        if (lexer->lookahead != '*') return false;
        lexer->advance(lexer, false);
        unsigned depth = 1;
        while (depth && !lexer->eof(lexer)) {
            const int32_t c = lexer->lookahead;
            lexer->advance(lexer, false);
            if (c == '/' && lexer->lookahead == '*') {
                ++depth;
                lexer->advance(lexer, false);
            } else if (c == '*' && lexer->lookahead == '/') {
                --depth;
                lexer->advance(lexer, false);
            }
        }
        lexer->result_symbol = BLOCK_COMMENT;
        return true;
    }
    if (valid[DOLLAR_STRING] && lexer->lookahead == '$') {
        int32_t tag[1024] = { '$' };
        size_t length = 1;
        lexer->advance(lexer, false);
        if (tag_start(lexer->lookahead)) {
            do {
                if (length == sizeof(tag) / sizeof(*tag) - 1) return false;
                tag[length++] = lexer->lookahead;
                lexer->advance(lexer, false);
            } while (tag_start(lexer->lookahead) ||
                     (lexer->lookahead >= '0' && lexer->lookahead <= '9'));
        }
        if (lexer->lookahead != '$') return false;
        tag[length++] = '$';
        lexer->advance(lexer, false);
        while (!lexer->eof(lexer)) {
            size_t i = 0;
            while (i < length && lexer->lookahead == tag[i]) {
                ++i;
                lexer->advance(lexer, false);
            }
            if (i == length) break;
            if (i == 0) lexer->advance(lexer, false);
        }
        lexer->result_symbol = DOLLAR_STRING;
        return true;
    }
    return false;
}
