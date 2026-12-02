[
  (line_comment)
  (block_comment)
] @comment

[
  (string)
  (dollar_string)
] @string

(number) @number
(parameter) @variable.parameter
(operator) @operator
(punctuation) @punctuation.delimiter

((identifier) @constant.builtin
  (#match? @constant.builtin "(?i)^(true|false|null)$"))

((identifier) @type.builtin
  (#match? @type.builtin "(?i)^(bigint|bigserial|bit|boolean|bytea|char|date|decimal|double|float|int|integer|interval|json|jsonb|numeric|oid|real|record|serial|smallint|text|time|timestamp|uuid|varchar|void)$"))

((identifier) @keyword
  (#match? @keyword "(?i)^(add|all|alter|analyze|and|any|array|as|asc|assert|begin|between|by|call|case|cast|close|collate|column|commit|conflict|constant|constraint|continue|create|cross|cursor|debug|declare|default|delete|desc|diagnostics|distinct|do|drop|else|elsif|end|errcode|exception|execute|exists|exit|fetch|filter|first|for|foreach|from|full|function|get|grant|group|having|hint|if|ilike|in|info|inner|insert|intersect|into|is|join|last|lateral|left|like|limit|lock|log|loop|materialized|merge|message|move|next|not|notice|nulls|offset|on|only|open|or|order|outer|over|partition|perform|procedure|query|raise|recursive|references|return|returning|reverse|revoke|right|rollback|row|rowcount|select|set|slice|sqlstate|stacked|strict|table|then|truncate|type|union|unique|update|using|values|warning|when|where|while|window|with)$"))

; The enclosing SQL grammar colors the body as a string by default.
(identifier) @variable
(quoted_identifier) @variable
