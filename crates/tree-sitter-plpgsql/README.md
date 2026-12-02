# PL/pgSQL syntax highlighting for Blanco

This Tree-sitter grammar tokenizes procedural code and embedded PostgreSQL SQL
for highlighting. It tolerates incomplete statements and does not validate
PL/pgSQL. Nested block comments and dollar-quoted strings use an external
scanner. The enclosing PostgreSQL grammar supplies the body byte range.

After changing the grammar, run `scripts/generate-parser.sh`. The build
uses only the committed compressed parser and does not require Node or the
Tree-sitter CLI.
