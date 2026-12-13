const PREC = {
  LAMBDA: 1,
  COALESCE: 2,
  OR: 3,
  AND: 4,
  BIT_OR: 5,
  BIT_XOR: 6,
  BIT_AND: 7,
  EQUALITY: 8,
  COMPARE: 9,
  SHIFT: 10,
  ADD: 11,
  MUL: 12,
  UNARY: 13,
  CAST: 14,
  POSTFIX: 15,
  ASSIGN: 0,
};

function commaSep1(rule) {
  return seq(rule, repeat(seq(',', rule)), optional(','));
}

function commaSep(rule) {
  return optional(commaSep1(rule));
}

module.exports = grammar({
  name: 'keel',

  extras: $ => [
    /\s/,
    $.line_comment,
    $.block_comment,
  ],

  externals: $ => [
    $.block_comment,
    $._sql_string_start,
    $._raw_string_start,
    $.raw_string_content,
    $._raw_string_end,
    $.string_content,
    $._interp_start,
    $._error_sentinel,
  ],

  word: $ => $.identifier,

  supertypes: $ => [
    $._item,
    $._statement,
    $._expression,
    $._type,
    $._pattern,
  ],

  conflicts: $ => [
    [$.field_declaration],
    [$.module_path],
  ],

  rules: {
    source_file: $ => repeat(choice(
      $.module_declaration,
      $.import_declaration,
      $._item,
      ';',
    )),

    // --- Module & Imports ---

    module_declaration: $ => seq(
      'module',
      field('name', $.module_path),
    ),

    module_path: $ => seq(
      $.identifier,
      repeat(seq('.', $.identifier)),
    ),

    import_declaration: $ => seq(
      'import',
      field('path', $.module_path),
      optional(seq('.', $.import_list)),
      optional(seq('as', field('alias', $.identifier))),
    ),

    import_list: $ => seq(
      '{',
      commaSep($.identifier),
      '}',
    ),

    // --- Attributes & Visibility ---

    visibility_modifier: _ => 'pub',

    attribute: $ => prec.right(seq(
      '@',
      field('name', choice($.identifier, 'unsafe')),
      optional(seq(
        '(',
        commaSep($.attribute_argument),
        ')',
      )),
    )),

    attribute_argument: $ => seq(
      $._expression,
      optional(seq(choice('..', '..='), $._expression)),
    ),

    _item_modifiers: $ => repeat1(choice(
      $.attribute,
      $.visibility_modifier,
    )),

    // --- Top-Level Items ---

    _item: $ => choice(
      $.function_declaration,
      $.extern_function_declaration,
      $.struct_declaration,
      $.schema_declaration,
      $.enum_declaration,
      $.impl_declaration,
      $.trait_declaration,
      $.capability_declaration,
      $.opaque_type_declaration,
      $.type_alias_declaration,
      $.const_declaration,
      $.test_declaration,
    ),

    function_declaration: $ => seq(
      optional($._item_modifiers),
      'fn',
      field('name', $.identifier),
      optional(field('type_parameters', $.type_parameters)),
      field('parameters', $.parameters),
      optional(seq('->', field('return_type', $._type))),
      optional(field('error_union', $.error_union)),
      field('body', $.block),
    ),

    function_signature: $ => seq(
      optional($._item_modifiers),
      'fn',
      field('name', $.identifier),
      optional(field('type_parameters', $.type_parameters)),
      field('parameters', $.parameters),
      optional(seq('->', field('return_type', $._type))),
      optional(field('error_union', $.error_union)),
    ),

    extern_function_declaration: $ => seq(
      optional($._item_modifiers),
      'extern',
      optional(field('abi', $.string_literal)),
      'fn',
      field('name', $.identifier),
      field('parameters', $.parameters),
      optional(seq('->', field('return_type', $._type))),
      optional(seq('=', field('symbol', $.string_literal))),
    ),

    error_union: $ => seq(
      '!',
      $._type_path,
      repeat(seq('|', $._type_path)),
    ),

    type_parameters: $ => seq(
      '[',
      commaSep1(alias($.identifier, $.type_identifier)),
      ']',
    ),

    parameters: $ => seq(
      '(',
      commaSep($.parameter),
      ')',
    ),

    parameter: $ => choice(
      seq(
        optional(field('modifier', choice('inout', 'mut'))),
        field('name', alias('self', $.self_parameter)),
        optional(seq(':', field('type', $._type))),
      ),
      seq(
        optional(field('modifier', choice('inout', 'mut'))),
        field('name', $.identifier),
        ':',
        field('type', $._type),
      ),
    ),

    struct_declaration: $ => seq(
      optional($._item_modifiers),
      'struct',
      field('name', alias($.identifier, $.type_identifier)),
      optional(field('type_parameters', $.type_parameters)),
      field('body', $.field_declaration_list),
    ),

    schema_declaration: $ => seq(
      optional($._item_modifiers),
      'schema',
      field('name', alias($.identifier, $.type_identifier)),
      optional(field('type_parameters', $.type_parameters)),
      field('body', $.field_declaration_list),
    ),

    field_declaration_list: $ => seq(
      '{',
      repeat(seq($.field_declaration, optional(choice(',', ';')))),
      '}',
    ),

    field_declaration: $ => seq(
      repeat($.attribute),
      optional($.visibility_modifier),
      field('name', $.identifier),
      ':',
      field('type', $._type),
      repeat($.attribute),
      optional(seq('=', field('default', $._expression))),
    ),

    enum_declaration: $ => seq(
      optional($._item_modifiers),
      'enum',
      field('name', alias($.identifier, $.type_identifier)),
      optional(field('type_parameters', $.type_parameters)),
      field('body', $.enum_variant_list),
    ),

    enum_variant_list: $ => seq(
      '{',
      repeat(seq($.enum_variant, optional(choice(',', ';')))),
      '}',
    ),

    enum_variant: $ => seq(
      repeat($.attribute),
      field('name', $.identifier),
      optional(seq(
        '(',
        commaSep($.enum_variant_field),
        ')',
      )),
    ),

    enum_variant_field: $ => choice(
      seq(
        repeat($.attribute),
        field('name', $.identifier),
        ':',
        field('type', $._type),
      ),
      seq(
        repeat($.attribute),
        field('type', $._type),
      ),
    ),

    impl_declaration: $ => seq(
      optional($._item_modifiers),
      'impl',
      field('type', alias($.identifier, $.type_identifier)),
      optional(field('type_parameters', $.type_parameters)),
      field('body', $.declaration_list),
    ),

    trait_declaration: $ => seq(
      optional($._item_modifiers),
      'trait',
      field('name', alias($.identifier, $.type_identifier)),
      optional(field('type_parameters', $.type_parameters)),
      field('body', $.trait_declaration_list),
    ),

    declaration_list: $ => seq(
      '{',
      repeat(choice($.function_declaration, ';')),
      '}',
    ),

    trait_declaration_list: $ => seq(
      '{',
      repeat(choice($.function_declaration, $.function_signature, ';')),
      '}',
    ),

    capability_declaration: $ => seq(
      optional($._item_modifiers),
      'capability',
      field('name', $.identifier),
      ':',
      field('type', $._type),
    ),

    opaque_type_declaration: $ => seq(
      optional($._item_modifiers),
      'opaque',
      'type',
      field('name', alias($.identifier, $.type_identifier)),
    ),

    type_alias_declaration: $ => seq(
      optional($._item_modifiers),
      'type',
      field('name', alias($.identifier, $.type_identifier)),
      optional(field('type_parameters', $.type_parameters)),
      '=',
      field('type', $._type),
    ),

    const_declaration: $ => seq(
      optional($._item_modifiers),
      choice('const', 'let'),
      field('name', $.identifier),
      optional(seq(':', field('type', $._type))),
      '=',
      field('value', $._expression),
    ),

    test_declaration: $ => seq(
      optional($._item_modifiers),
      'test',
      field('name', $.string_literal),
      field('body', $.block),
    ),

    // --- Types ---

    _type: $ => choice(
      $.unit_type,
      $.tuple_type,
      $.parenthesized_type,
      $.function_type,
      $.generic_type,
      $._type_path,
      $.optional_type,
    ),

    _type_path: $ => choice(
      $.scoped_type_identifier,
      $.type_identifier,
    ),

    type_identifier: $ => $.identifier,

    scoped_type_identifier: $ => prec.left(PREC.POSTFIX + 2, seq(
      field('path', choice($.identifier, $.scoped_type_identifier)),
      '.',
      field('name', alias($.identifier, $.type_identifier)),
    )),

    generic_type: $ => prec(PREC.POSTFIX + 1, seq(
      field('type', $._type_path),
      field('type_arguments', $.type_arguments),
    )),

    type_arguments: $ => seq(
      '[',
      commaSep1($._type),
      ']',
    ),

    unit_type: _ => seq('(', ')'),

    parenthesized_type: $ => seq('(', $._type, ')'),

    tuple_type: $ => seq(
      '(',
      $._type,
      ',',
      commaSep($._type),
      ')',
    ),

    function_type: $ => prec.right(seq(
      'fn',
      '(',
      commaSep($._type),
      ')',
      optional(seq('->', field('return_type', $._type))),
    )),

    optional_type: $ => prec.left(PREC.POSTFIX + 1, seq(
      $._type,
      '?',
    )),

    // --- Blocks & Statements ---

    block: $ => seq(
      '{',
      repeat(choice($._statement, ';')),
      '}',
    ),

    _statement: $ => choice(
      $.let_statement,
      $.return_statement,
      $.break_statement,
      $.continue_statement,
      $.while_statement,
      $.while_let_statement,
      $.for_statement,
      $.defer_statement,
      $.assignment_statement,
      $.expression_statement,
    ),

    let_statement: $ => choice(
      seq(
        'let',
        optional('mut'),
        field('name', $.identifier),
        optional(seq(':', field('type', $._type))),
        '=',
        field('value', $._expression),
      ),
      seq(
        'let',
        field('pattern', $.tuple_pattern),
        '=',
        field('value', $._expression),
      ),
    ),

    tuple_pattern: $ => seq(
      '(',
      commaSep1($.identifier),
      ')',
    ),

    return_statement: $ => prec.right(seq(
      'return',
      optional($._expression),
    )),

    break_statement: _ => 'break',
    continue_statement: _ => 'continue',

    while_statement: $ => seq(
      'while',
      field('condition', $._expression_no_struct),
      field('body', $.block),
    ),

    while_let_statement: $ => seq(
      'while',
      'let',
      field('pattern', $._pattern),
      '=',
      field('value', $._expression_no_struct),
      field('body', $.block),
    ),

    for_statement: $ => seq(
      'for',
      field('pattern', choice($.identifier, $.tuple_pattern)),
      'in',
      field('value', choice($.range_expression, $._expression_no_struct)),
      field('body', $.block),
    ),

    range_expression: $ => prec.left(PREC.COALESCE, seq(
      field('start', $._expression_no_struct),
      field('operator', choice('..', '..=')),
      field('end', $._expression_no_struct),
    )),

    defer_statement: $ => seq(
      'defer',
      $._expression,
    ),

    assignment_statement: $ => prec.right(PREC.ASSIGN, seq(
      field('left', $._expression),
      field('operator', choice('=', '+=', '-=', '*=', '/=', '|=', '&=', '^=')),
      field('right', $._expression),
    )),

    expression_statement: $ => $._expression,

    // --- Expressions ---

    _expression: $ => choice(
      $._primary_expression,
      $.unary_expression,
      $.inout_expression,
      $.binary_expression,
      $.coalesce_expression,
      $.catch_expression,
      $.cast_expression,
      $.try_expression,
      $.call_expression,
      $.field_expression,
      $.index_expression,
      $.struct_literal,
      $.lambda_expression,
    ),

    _primary_expression: $ => choice(
      $.identifier,
      $.integer_literal,
      $.float_literal,
      $.boolean_literal,
      $.char_literal,
      $.string_literal,
      $.raw_string_literal,
      $.sql_literal,
      $.unit_expression,
      $.parenthesized_expression,
      $.tuple_expression,
      $.list_literal,
      $.block,
      $.unsafe_expression,
      $.arena_expression,
      $.if_expression,
      $.if_let_expression,
      $.match_expression,
      $.with_expression,
    ),

    _expression_no_struct: $ => choice(
      $._primary_expression_no_struct,
      alias($.unary_expression_no_struct, $.unary_expression),
      alias($.inout_expression_no_struct, $.inout_expression),
      alias($.binary_expression_no_struct, $.binary_expression),
      alias($.coalesce_expression_no_struct, $.coalesce_expression),
      alias($.cast_expression_no_struct, $.cast_expression),
      alias($.try_expression_no_struct, $.try_expression),
      alias($.call_expression_no_struct, $.call_expression),
      alias($.field_expression_no_struct, $.field_expression),
      alias($.index_expression_no_struct, $.index_expression),
      alias($.lambda_expression_no_struct, $.lambda_expression),
    ),

    _primary_expression_no_struct: $ => choice(
      $.identifier,
      $.integer_literal,
      $.float_literal,
      $.boolean_literal,
      $.char_literal,
      $.string_literal,
      $.raw_string_literal,
      $.sql_literal,
      $.unit_expression,
      $.parenthesized_expression,
      $.tuple_expression,
      $.list_literal,
      $.unsafe_expression,
      $.arena_expression,
      $.if_expression,
      $.if_let_expression,
      $.match_expression,
      $.with_expression,
    ),

    unit_expression: _ => seq('(', ')'),

    parenthesized_expression: $ => seq('(', $._expression, ')'),

    tuple_expression: $ => seq(
      '(',
      $._expression,
      ',',
      commaSep($._expression),
      ')',
    ),

    list_literal: $ => seq(
      '[',
      commaSep($._expression),
      ']',
    ),

    struct_literal: $ => prec.left(PREC.POSTFIX, seq(
      field('name', choice(
        alias($.identifier, $.type_identifier),
        $.field_expression,
      )),
      field('body', $.struct_field_initializer_list),
    )),

    struct_field_initializer_list: $ => seq(
      '{',
      commaSep($.struct_field_initializer),
      '}',
    ),

    struct_field_initializer: $ => choice(
      seq(
        field('name', $.identifier),
        ':',
        field('value', $._expression),
      ),
      field('name', $.identifier),
    ),

    call_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('function', $._expression),
      field('arguments', $.arguments),
    )),

    call_expression_no_struct: $ => prec.left(PREC.POSTFIX, seq(
      field('function', $._expression_no_struct),
      field('arguments', $.arguments),
    )),

    arguments: $ => seq(
      '(',
      commaSep($.argument),
      ')',
    ),

    argument: $ => choice(
      seq(
        field('name', $.identifier),
        ':',
        field('value', $._expression),
      ),
      $._expression,
    ),

    field_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('value', $._expression),
      '.',
      field('field', choice($.identifier, $.tuple_index)),
    )),

    field_expression_no_struct: $ => prec.left(PREC.POSTFIX, seq(
      field('value', $._expression_no_struct),
      '.',
      field('field', choice($.identifier, $.tuple_index)),
    )),

    tuple_index: _ => token.immediate(/[0-9]+/),

    index_expression: $ => prec.left(PREC.POSTFIX, seq(
      field('value', $._expression),
      '[',
      field('index', $._expression),
      ']',
    )),

    index_expression_no_struct: $ => prec.left(PREC.POSTFIX, seq(
      field('value', $._expression_no_struct),
      '[',
      field('index', $._expression),
      ']',
    )),

    try_expression: $ => prec.left(PREC.POSTFIX, seq(
      $._expression,
      '?',
    )),

    try_expression_no_struct: $ => prec.left(PREC.POSTFIX, seq(
      $._expression_no_struct,
      '?',
    )),

    cast_expression: $ => prec.left(PREC.CAST, seq(
      field('value', $._expression),
      'as',
      field('type', $._type),
    )),

    cast_expression_no_struct: $ => prec.left(PREC.CAST, seq(
      field('value', $._expression_no_struct),
      'as',
      field('type', $._type),
    )),

    unary_expression: $ => prec(PREC.UNARY, seq(
      field('operator', choice('-', '!', 'not', '~')),
      field('operand', $._expression),
    )),

    unary_expression_no_struct: $ => prec(PREC.UNARY, seq(
      field('operator', choice('-', '!', 'not', '~')),
      field('operand', $._expression_no_struct),
    )),

    inout_expression: $ => prec(PREC.UNARY, seq(
      'inout',
      field('operand', $._expression),
    )),

    inout_expression_no_struct: $ => prec(PREC.UNARY, seq(
      'inout',
      field('operand', $._expression_no_struct),
    )),

    binary_expression: $ => {
      const table = [
        [PREC.OR, choice('||', 'or')],
        [PREC.AND, choice('&&', 'and')],
        [PREC.BIT_OR, '|'],
        [PREC.BIT_XOR, '^'],
        [PREC.BIT_AND, '&'],
        [PREC.EQUALITY, choice('==', '!=')],
        [PREC.COMPARE, choice('<', '<=', '>', '>=')],
        [PREC.SHIFT, choice('<<', '>>', '>>>')],
        [PREC.ADD, choice('+', '-')],
        [PREC.MUL, choice('*', '/', '%')],
      ];
      return choice(...table.map(([precedence, operator]) =>
        prec.left(precedence, seq(
          field('left', $._expression),
          field('operator', operator),
          field('right', $._expression),
        )),
      ));
    },

    binary_expression_no_struct: $ => {
      const table = [
        [PREC.OR, choice('||', 'or')],
        [PREC.AND, choice('&&', 'and')],
        [PREC.BIT_OR, '|'],
        [PREC.BIT_XOR, '^'],
        [PREC.BIT_AND, '&'],
        [PREC.EQUALITY, choice('==', '!=')],
        [PREC.COMPARE, choice('<', '<=', '>', '>=')],
        [PREC.SHIFT, choice('<<', '>>', '>>>')],
        [PREC.ADD, choice('+', '-')],
        [PREC.MUL, choice('*', '/', '%')],
      ];
      return choice(...table.map(([precedence, operator]) =>
        prec.left(precedence, seq(
          field('left', $._expression_no_struct),
          field('operator', operator),
          field('right', $._expression_no_struct),
        )),
      ));
    },

    coalesce_expression: $ => prec.left(PREC.COALESCE, seq(
      field('left', $._expression),
      '??',
      field('right', $._expression),
    )),

    coalesce_expression_no_struct: $ => prec.left(PREC.COALESCE, seq(
      field('left', $._expression_no_struct),
      '??',
      field('right', $._expression_no_struct),
    )),

    catch_expression: $ => prec.left(PREC.COALESCE, seq(
      field('value', $._expression),
      'catch',
      field('body', $.catch_block),
    )),

    catch_block: $ => seq(
      '{',
      optional(seq(field('error', $.identifier), '=>')),
      repeat(choice($._statement, ';')),
      '}',
    ),

    lambda_expression: $ => prec.right(PREC.LAMBDA, choice(
      seq(
        '||',
        field('body', $._expression),
      ),
      seq(
        '|',
        commaSep($.lambda_parameter),
        '|',
        field('body', $._expression),
      ),
    )),

    lambda_expression_no_struct: $ => prec.right(PREC.LAMBDA, choice(
      seq(
        '||',
        field('body', $._expression_no_struct),
      ),
      seq(
        '|',
        commaSep($.lambda_parameter),
        '|',
        field('body', $._expression_no_struct),
      ),
    )),

    lambda_parameter: $ => seq(
      field('name', $.identifier),
      optional(seq(':', field('type', $._type))),
    ),

    unsafe_expression: $ => seq('unsafe', $.block),

    arena_expression: $ => seq('arena', $.block),

    with_expression: $ => seq(
      'with',
      '(',
      commaSep($.with_binding),
      ')',
      field('body', $.block),
    ),

    with_binding: $ => seq(
      field('capability', $.module_path),
      '=',
      field('value', $._expression),
    ),

    if_expression: $ => seq(
      'if',
      field('condition', $._expression_no_struct),
      field('consequence', $.block),
      optional($.else_clause),
    ),

    if_let_expression: $ => seq(
      'if',
      'let',
      field('pattern', $._pattern),
      '=',
      field('value', $._expression_no_struct),
      field('consequence', $.block),
      optional($.else_clause),
    ),

    else_clause: $ => seq(
      'else',
      choice(
        $.if_expression,
        $.if_let_expression,
        $.block,
      ),
    ),

    match_expression: $ => seq(
      'match',
      field('value', $._expression_no_struct),
      field('body', $.match_block),
    ),

    match_block: $ => seq(
      '{',
      repeat(seq($.match_arm, optional(choice(',', ';')))),
      '}',
    ),

    match_arm: $ => seq(
      field('pattern', $._pattern),
      '=>',
      field('value', $._expression),
    ),

    // --- Patterns ---

    _pattern: $ => choice(
      $.wildcard_pattern,
      $.integer_literal,
      $.negative_literal,
      $.boolean_literal,
      $.string_literal,
      $.char_literal,
      $.enum_pattern,
      $.identifier,
    ),

    wildcard_pattern: _ => '_',

    negative_literal: $ => seq('-', $.integer_literal),

    enum_pattern: $ => choice(
      seq(
        field('enum', alias($.identifier, $.type_identifier)),
        '.',
        field('variant', $.identifier),
        optional(seq('(', commaSep($.identifier), ')')),
      ),
      seq(
        field('variant', $.identifier),
        '(',
        commaSep($.identifier),
        ')',
      ),
    ),

    // --- Literals & Tokens ---

    identifier: _ => /[a-zA-Z_][a-zA-Z0-9_]*/,

    integer_literal: _ => token(choice(
      /0[xX][0-9a-fA-F_]+/,
      /[0-9][0-9_]*/,
    )),

    float_literal: _ => token(/[0-9][0-9_]*\.[0-9][0-9_]*d?/),

    boolean_literal: _ => choice('true', 'false'),

    char_literal: _ => token(seq(
      optional('b'),
      "'",
      choice(/\\./, /[^'\\\n]/),
      "'",
    )),

    string_literal: $ => seq(
      '"',
      repeat(choice(
        $.string_content,
        $.escape_sequence,
        $.interpolation,
      )),
      '"',
    ),

    raw_string_literal: $ => seq(
      alias($._raw_string_start, '"""'),
      repeat(choice(
        $.raw_string_content,
        $.interpolation,
      )),
      alias($._raw_string_end, '"""'),
    ),

    sql_literal: $ => seq(
      alias($._sql_string_start, 'sql"""'),
      repeat(choice(
        $.raw_string_content,
        $.interpolation,
      )),
      alias($._raw_string_end, '"""'),
    ),

    escape_sequence: _ => token.immediate(/\\./),

    interpolation: $ => seq(
      alias($._interp_start, '{'),
      $._expression,
      '}',
    ),

    line_comment: _ => token(seq('//', /[^\n]*/)),
  },
});
