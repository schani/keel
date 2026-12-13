(function_declaration
  (visibility_modifier)? @context
  "fn" @context
  name: (_) @name) @item

(function_signature
  (visibility_modifier)? @context
  "fn" @context
  name: (_) @name) @item

(extern_function_declaration
  (visibility_modifier)? @context
  "extern" @context
  "fn" @context
  name: (_) @name) @item

(struct_declaration
  (visibility_modifier)? @context
  "struct" @context
  name: (_) @name) @item

(schema_declaration
  (visibility_modifier)? @context
  "schema" @context
  name: (_) @name) @item

(enum_declaration
  (visibility_modifier)? @context
  "enum" @context
  name: (_) @name) @item

(impl_declaration
  "impl" @context
  type: (_) @name) @item

(trait_declaration
  (visibility_modifier)? @context
  "trait" @context
  name: (_) @name) @item

(opaque_type_declaration
  (visibility_modifier)? @context
  "opaque" @context
  "type" @context
  name: (_) @name) @item

(type_alias_declaration
  (visibility_modifier)? @context
  "type" @context
  name: (_) @name) @item

(capability_declaration
  (visibility_modifier)? @context
  "capability" @context
  name: (_) @name) @item

(const_declaration
  (visibility_modifier)? @context
  "const" @context
  name: (_) @name) @item

(test_declaration
  "test" @context
  name: (_) @name) @item
