; The default language of DO is PL/pgSQL. The anchors exclude explicit
; LANGUAGE clauses on either side of the dollar-quoted code.
((do_statement
  (keyword_do) .
  (dollar_quoted_code (dollar_quoted_body) @injection.content) .)
 (#set! injection.language "plpgsql"))

; PostgreSQL folds unquoted identifiers to lowercase but preserves case
; inside double quotes. A name written as a string literal, as pgAdmin
; writes it, is folded too.
((do_statement
  (function_language [(identifier) (literal)] @_language)
  (dollar_quoted_code (dollar_quoted_body) @injection.content))
 (#match? @_language "^(?i:plpgsql)$|^\"plpgsql\"$|^'(?i:plpgsql)'$")
 (#set! injection.language "plpgsql"))

((do_statement
  (dollar_quoted_code (dollar_quoted_body) @injection.content)
  (function_language [(identifier) (literal)] @_language))
 (#match? @_language "^(?i:plpgsql)$|^\"plpgsql\"$|^'(?i:plpgsql)'$")
 (#set! injection.language "plpgsql"))

((create_function
  (function_language [(identifier) (literal)] @_language)
  (function_body (dollar_quoted_code (dollar_quoted_body) @injection.content)))
 (#match? @_language "^(?i:plpgsql)$|^\"plpgsql\"$|^'(?i:plpgsql)'$")
 (#set! injection.language "plpgsql"))

((create_function
  (function_body (dollar_quoted_code (dollar_quoted_body) @injection.content))
  (function_language [(identifier) (literal)] @_language))
 (#match? @_language "^(?i:plpgsql)$|^\"plpgsql\"$|^'(?i:plpgsql)'$")
 (#set! injection.language "plpgsql"))

((create_procedure
  (function_language [(identifier) (literal)] @_language)
  (procedure_body (dollar_quoted_code (dollar_quoted_body) @injection.content)))
 (#match? @_language "^(?i:plpgsql)$|^\"plpgsql\"$|^'(?i:plpgsql)'$")
 (#set! injection.language "plpgsql"))

((create_procedure
  (procedure_body (dollar_quoted_code (dollar_quoted_body) @injection.content))
  (function_language [(identifier) (literal)] @_language))
 (#match? @_language "^(?i:plpgsql)$|^\"plpgsql\"$|^'(?i:plpgsql)'$")
 (#set! injection.language "plpgsql"))
