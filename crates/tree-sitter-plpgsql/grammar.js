// PL/pgSQL interleaves procedural syntax with arbitrary PostgreSQL expressions
// and statements. Highlight their shared tokens without requiring a complete
// statement or attempting to validate the body while it is being edited.
module.exports = grammar({
  name: 'plpgsql',
  extras: _ => [/\s/],
  externals: $ => [$.block_comment, $.dollar_string],
  rules: {
    body: $ => repeat(choice(
      $.line_comment, $.block_comment, $.dollar_string, $.string,
      $.quoted_identifier, $.identifier, $.parameter, $.number,
      $.operator, $.punctuation,
    )),
    line_comment: _ => token(/--[^\r\n]*/),
    string: _ => token(choice(
      /[eE]'([^'\\]|''|\\[^\x00])*'/,
      /'([^']|'')*'/,
    )),
    quoted_identifier: _ => token(/"([^"]|"")*"/),
    identifier: _ => /[\p{XID_Start}_][\p{XID_Continue}$]*/,
    parameter: _ => /\$[0-9]+/,
    number: _ => token(choice(
      /0[xX][0-9a-fA-F_]+/, /0[oO][0-7_]+/, /0[bB][01_]+/,
      /([0-9][0-9_]*(\.[0-9][0-9_]*)?|\.[0-9][0-9_]*)([eE][+-]?[0-9][0-9_]*)?/,
    )),
    operator: _ => token(choice(':=', '::', '..', '-', '/', /[+*%^<>=~!@#&|?`]+/)),
    punctuation: _ => choice('(', ')', '[', ']', '{', '}', ',', '.', ';', ':'),
  },
});
