use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use tree_sitter::{Language, Node, Parser, Query, QueryCursor, StreamingIterator};

use crate::rust_syntax::Kind;
pub use crate::rust_syntax::{HttpMethod, join_route_paths, normalize_route_template};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub enum Grammar {
    JavaScript,
    TypeScript,
    Tsx,
    Python,
    Go,
    Java,
    C,
    Cpp,
    CSharp,
    Ruby,
    Php,
    Bash,
    Sql,
    Kotlin,
    Swift,
    Scala,
    Dart,
    Hcl,
    Lua,
    Zig,
    Elixir,
    ObjectiveC,
    PowerShell,
    Julia,
    Groovy,
    Vue,
    Svelte,
    Astro,
}

const SQL_TAGS: &str = "
(create_table (object_reference) @name) @definition.table
(create_view (object_reference) @name) @definition.view
(create_materialized_view (object_reference) @name) @definition.view
(create_function (keyword_function) . (object_reference) @name) @definition.function
(create_procedure [(keyword_procedure) (keyword_exists)] . (object_reference) @name) @definition.procedure
(create_trigger [(keyword_trigger) (keyword_exists)] . (object_reference) @name) @definition.trigger
(create_type (keyword_type) . (object_reference) @name) @definition.type
(create_schema [(keyword_schema) (keyword_exists)] . (identifier) @name) @definition.schema
(create_schema (keyword_schema) . (keyword_authorization) . (identifier) @name) @definition.schema
(relation (object_reference) @name) @reference.table
(insert (object_reference) @name) @reference.table
(from (object_reference) @name) @reference.table
(alter_table (object_reference) @name) @reference.table
(alter_view (object_reference) @name) @reference.table
(alter_materialized_view (object_reference) @name) @reference.table
(drop_table (object_reference) @name) @reference.table
(drop_view (object_reference) @name) @reference.table
(drop_materialized_view (object_reference) @name) @reference.table
(refresh_materialized_view (object_reference) @name) @reference.table
(create_index (object_reference) @name) @reference.table
(create_trigger (keyword_on) . (object_reference) @name) @reference.table
(create_trigger (keyword_from) . (object_reference) @name) @reference.table
(create_policy (keyword_on) . (object_reference) @name) @reference.table
(column_definition (keyword_references) . (object_reference) @name) @reference.table
(constraint (keyword_references) . (object_reference) @name) @reference.table
(create_trigger (keyword_execute) . [(keyword_function) (keyword_procedure)] . (object_reference) @name) @reference.call
(invocation (object_reference) @name) @reference.call
(column_definition custom_type: (object_reference) @name) @reference.type
(create_function custom_type: (object_reference) @name) @reference.type
(function_argument custom_type: (object_reference) @name) @reference.type
(alter_column type: (object_reference) @name) @reference.type
(alter_type (keyword_type) . (identifier) @name) @reference.type
(drop_type (object_reference) @name) @reference.type
";

// Jest/Vitest/Mocha/Playwright suites and test blocks, including modifier and
// table-driven `.each`/`.for` forms.
const JS_TEST_TAGS: &str = r#"
((call_expression
  function: (identifier) @_test
  arguments: (arguments . [(string) (template_string)] @name . (_))) @definition.test
  (#any-of? @_test "describe" "it" "test"))
((call_expression
  function: (member_expression
    object: (identifier) @_test
    property: (property_identifier) @_mod)
  arguments: (arguments . [(string) (template_string)] @name)) @definition.test
  (#any-of? @_test "describe" "it" "test")
  (#any-of? @_mod "only" "skip" "todo" "concurrent" "sequential" "fails" "describe"))
((call_expression
  function: (member_expression
    object: (member_expression
      object: (identifier) @_test
      property: (property_identifier) @_sub)
    property: (property_identifier) @_mod)
  arguments: (arguments . [(string) (template_string)] @name)) @definition.test
  (#any-of? @_test "describe" "it" "test")
  (#any-of? @_sub "describe" "only" "skip" "concurrent" "sequential")
  (#any-of? @_mod "only" "skip" "todo" "concurrent" "sequential" "fails" "serial" "parallel"))
((call_expression
  function: (call_expression
    function: (member_expression
      object: (identifier) @_test
      property: (property_identifier) @_each))
  arguments: (arguments . [(string) (template_string)] @name)) @definition.test
  (#any-of? @_test "describe" "it" "test")
  (#any-of? @_each "each" "for"))
((call_expression
  function: (call_expression
    function: (member_expression
      object: (member_expression
        object: (identifier) @_test
        property: (property_identifier) @_mod)
      property: (property_identifier) @_each))
  arguments: (arguments . [(string) (template_string)] @name)) @definition.test
  (#any-of? @_test "describe" "it" "test")
  (#any-of? @_mod "only" "skip" "concurrent" "sequential" "describe")
  (#any-of? @_each "each" "for"))
"#;

// RSpec example groups and examples (`describe`, `context`, `it`, `specify`),
// both bare and under `RSpec.describe`.
const RUBY_TEST_TAGS: &str = r#"
((call
  !receiver
  method: (identifier) @_test
  arguments: (argument_list . [(string) (constant) (scope_resolution)] @name)
  block: [(do_block) (block)]) @definition.test
  (#any-of? @_test
    "describe" "context" "it" "specify"
    "xdescribe" "fdescribe" "xcontext" "fcontext"
    "xit" "fit" "xspecify" "fspecify"))
((call
  receiver: [
    (constant) @_rspec
    (scope_resolution name: (constant) @_rspec)
  ]
  method: (identifier) @_test
  arguments: (argument_list . [(string) (constant) (scope_resolution)] @name)
  block: [(do_block) (block)]) @definition.test
  (#eq? @_rspec "RSpec")
  (#any-of? @_test "describe" "fdescribe" "xdescribe" "shared_examples" "shared_context"))
"#;

// C# declarations, base/interface inheritance, attributes, and direct, generic,
// and namespace-qualified calls (capturing both final receiver and method name).
const CSHARP_TAGS: &str = r#"
(namespace_declaration name: (_) @name) @definition.module
(class_declaration name: (identifier) @name) @definition.class
(struct_declaration name: (identifier) @name) @definition.struct
(interface_declaration name: (identifier) @name) @definition.interface
(enum_declaration name: (identifier) @name) @definition.enum
(record_declaration name: (identifier) @name) @definition.record
(delegate_declaration name: (identifier) @name) @definition.type
(method_declaration name: (identifier) @name) @definition.method
(constructor_declaration name: (identifier) @name) @definition.constructor
(property_declaration name: (identifier) @name) @definition.property

(base_list [
  (identifier) @name
  (generic_name (identifier) @name)
  (qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
  (alias_qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
  (primary_constructor_base_type
    type: [
      (identifier) @name
      (generic_name (identifier) @name)
      (qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
      (alias_qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
    ])
]) @reference.implementation

(attribute
  name: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
    (alias_qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
  ]) @reference.type

(object_creation_expression
  type: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
    (alias_qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
  ]) @reference.class

(type_parameter_constraints_clause (identifier) @name) @reference.class
(type_parameter_constraint
  type: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
  ]) @reference.class
(variable_declaration
  type: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: [(identifier) @name (generic_name (identifier) @name)])
  ]) @reference.class

(invocation_expression
  function: [
    (identifier) @name
    (generic_name (identifier) @name)
  ]) @reference.call
(invocation_expression
  function: (member_access_expression
    name: [
      (identifier) @name
      (generic_name (identifier) @name)
    ])) @reference.send
(invocation_expression
  function: (conditional_access_expression
    (member_binding_expression
      name: [
        (identifier) @name
        (generic_name (identifier) @name)
      ]))) @reference.send
(invocation_expression
  function: (member_access_expression
    expression: [
      (member_access_expression
        name: [(identifier) @name (generic_name (identifier) @name)])
      (qualified_name
        name: [(identifier) @name (generic_name (identifier) @name)])
      (alias_qualified_name
        name: [(identifier) @name (generic_name (identifier) @name)])
      (generic_name (identifier) @name)
    ])) @reference.class
((invocation_expression
  function: (member_access_expression
    expression: (identifier) @name)) @reference.class
  (#match? @name "^[A-Z]"))
"#;

// Member patterns are anchored to a type body or the file so that locals
// inside function bodies never become outline rows or resolution targets.
const KOTLIN_TAGS: &str = r#"
(class_declaration "class" name: (identifier) @name) @definition.class
(class_declaration "interface" name: (identifier) @name) @definition.interface
(object_declaration name: (identifier) @name) @definition.object
(type_alias type: (identifier) @name) @definition.type
(source_file (function_declaration name: (identifier) @name) @definition.function)
(class_body (function_declaration name: (identifier) @name) @definition.method)
(enum_class_body (function_declaration name: (identifier) @name) @definition.method)
(source_file
  (property_declaration (variable_declaration (identifier) @name)) @definition.property)
(class_body
  (property_declaration (variable_declaration (identifier) @name)) @definition.property)
(call_expression . (identifier) @name) @reference.call
(call_expression . (navigation_expression (identifier) @name .)) @reference.call
(delegation_specifier [
  (user_type (identifier) @name)
  (constructor_invocation (user_type (identifier) @name))
  (explicit_delegation (user_type (identifier) @name))
]) @reference.implementation
"#;

const SWIFT_TAGS: &str = r#"
(class_declaration declaration_kind: "class" name: (type_identifier) @name) @definition.class
(class_declaration declaration_kind: "struct" name: (type_identifier) @name) @definition.struct
(class_declaration declaration_kind: "enum" name: (type_identifier) @name) @definition.enum
(class_declaration declaration_kind: "actor" name: (type_identifier) @name) @definition.actor
(protocol_declaration name: (type_identifier) @name) @definition.protocol
(typealias_declaration name: (type_identifier) @name) @definition.type
(source_file (function_declaration name: (simple_identifier) @name) @definition.function)
(class_body (function_declaration name: (simple_identifier) @name) @definition.method)
(enum_class_body (function_declaration name: (simple_identifier) @name) @definition.method)
(protocol_body
  (protocol_function_declaration name: (simple_identifier) @name) @definition.method)
(class_body (init_declaration "init" @name) @definition.constructor)
(enum_class_body (init_declaration "init" @name) @definition.constructor)
(source_file
  (property_declaration
    name: (pattern bound_identifier: (simple_identifier) @name)) @definition.property)
(class_body
  (property_declaration
    name: (pattern bound_identifier: (simple_identifier) @name)) @definition.property)
(enum_class_body
  (property_declaration
    name: (pattern bound_identifier: (simple_identifier) @name)) @definition.property)
(call_expression . (simple_identifier) @name) @reference.call
(call_expression
  . (navigation_expression
      suffix: (navigation_suffix suffix: (simple_identifier) @name))) @reference.call
(inheritance_specifier
  inherits_from: (user_type (type_identifier) @name)) @reference.implementation
"#;

const SCALA_TAGS: &str = r#"
(class_definition name: (identifier) @name) @definition.class
(object_definition name: (identifier) @name) @definition.object
(trait_definition name: (identifier) @name) @definition.trait
(enum_definition name: (identifier) @name) @definition.enum
(compilation_unit (type_definition name: (type_identifier) @name) @definition.type)
(template_body (type_definition name: (type_identifier) @name) @definition.type)
(compilation_unit (function_definition name: (identifier) @name) @definition.function)
(template_body
  [(function_definition name: (identifier) @name)
   (function_declaration name: (identifier) @name)] @definition.method)
(compilation_unit
  [(val_definition pattern: (identifier) @name)
   (var_definition pattern: (identifier) @name)] @definition.variable)
(template_body
  [(val_definition pattern: (identifier) @name)
   (var_definition pattern: (identifier) @name)
   (val_declaration name: (identifier) @name)
   (var_declaration name: (identifier) @name)] @definition.variable)
((call_expression
  function: (call_expression
    function: (identifier) @_test
    arguments: (arguments . (string) @name))
  arguments: (block)) @definition.test
  (#any-of? @_test "test" "it"))
(call_expression function: (identifier) @name) @reference.call
(call_expression function: (field_expression field: (identifier) @name)) @reference.call
(call_expression
  function: (generic_function function: (identifier) @name)) @reference.call
(instance_expression (type_identifier) @name) @reference.class
(extends_clause type: (type_identifier) @name) @reference.class
"#;

const DART_TAGS: &str = r#"
(class_declaration name: (identifier) @name) @definition.class
(mixin_declaration name: (identifier) @name) @definition.mixin
(extension_declaration name: (identifier) @name) @definition.extension
(extension_type_declaration
  name: (extension_type_name (identifier) @name)) @definition.class
(enum_declaration name: (identifier) @name) @definition.enum
(type_alias . (type_identifier) @name) @definition.type
(function_declaration
  signature: [
    (function_signature name: (identifier) @name)
    (getter_signature name: (identifier) @name)
    (setter_signature name: (identifier) @name)
  ]) @definition.function
(top_level_variable_declaration [
  (static_final_declaration_list (static_final_declaration name: (identifier) @name))
  (initialized_identifier_list (initialized_identifier name: (identifier) @name))
]) @definition.variable
(method_declaration
  signature: (method_signature [
    (function_signature name: (identifier) @name)
    (getter_signature name: (identifier) @name)
    (setter_signature name: (identifier) @name)
  ])) @definition.method
(method_declaration
  signature: (method_signature [
    (constructor_signature name: (identifier) @name . parameters: (formal_parameter_list))
    (factory_constructor_signature
      name: (identifier) @name . parameters: (formal_parameter_list))
  ])) @definition.constructor
(member_declaration
  (declaration [
    (function_signature name: (identifier) @name)
    (getter_signature name: (identifier) @name)
    (setter_signature name: (identifier) @name)
  ])) @definition.method
(member_declaration
  (declaration [
    (constructor_signature name: (identifier) @name . parameters: (formal_parameter_list))
    (constant_constructor_signature
      name: (identifier) @name . parameters: (formal_parameter_list))
    (factory_constructor_signature
      name: (identifier) @name . parameters: (formal_parameter_list))
    (redirecting_factory_constructor_signature
      name: (identifier) @name . parameters: (formal_parameter_list))
  ])) @definition.constructor
(member_declaration
  (declaration [
    (static_final_declaration_list (static_final_declaration name: (identifier) @name))
    (initialized_identifier_list (initialized_identifier name: (identifier) @name))
  ])) @definition.field
((call_expression
  function: (identifier) @_test
  arguments: (arguments . (string_literal) @name)) @definition.test
  (#any-of? @_test "test" "testWidgets"))
(call_expression function: (identifier) @name) @reference.call
(call_expression
  function: [
    (member_expression property: (identifier) @name)
    (null_aware_member_expression property: (identifier) @name)
  ]) @reference.call
(cascade_call_expression property: (identifier) @name) @reference.call
(new_expression type: (type . (type_identifier) @name)) @reference.class
(const_object_expression type: (type . (type_identifier) @name)) @reference.class
(superclass type: (type . (type_identifier) @name)) @reference.class
(interfaces (type . (type_identifier) @name)) @reference.implementation
(mixins (type . (type_identifier) @name)) @reference.implementation
"#;

// Block names follow Terraform's reference syntax. References are collected
// from expressions while walking the tree.
const HCL_TAGS: &str = r#"
((config_file (body (block . (identifier) @name) @definition.block))
  (#not-eq? @name "locals"))
((config_file
  (body
    (block . (identifier) @_locals
      (body (attribute . (identifier) @name) @definition.local))))
  (#eq? @_locals "locals"))
"#;

const LUA_TAGS: &str = r#"
(function_declaration
  name: [
    (identifier) @name
    (dot_index_expression field: (identifier) @name)
  ]) @definition.function
(function_declaration
  name: (method_index_expression method: (identifier) @name)) @definition.method
(assignment_statement
  (variable_list
    . name: [
      (identifier) @name
      (dot_index_expression field: (identifier) @name)
    ])
  (expression_list . value: (function_definition))) @definition.function
((function_call
  name: (identifier) @_test
  arguments: (arguments . (string) @name . (function_definition))) @definition.test
  (#any-of? @_test "it" "test"))
(function_call
  name: [
    (identifier) @name
    (dot_index_expression field: (identifier) @name)
    (method_index_expression method: (identifier) @name)
  ]) @reference.call
"#;

const ZIG_TAGS: &str = r#"
(source_file (variable_declaration . (identifier) @name) @definition.constant)
(struct_declaration (variable_declaration . (identifier) @name) @definition.constant)
(enum_declaration (variable_declaration . (identifier) @name) @definition.constant)
(union_declaration (variable_declaration . (identifier) @name) @definition.constant)
(opaque_declaration (variable_declaration . (identifier) @name) @definition.constant)
(function_declaration name: (identifier) @name) @definition.function
(test_declaration [(string) (identifier)] @name) @definition.test
(test_declaration "test" @name . (block)) @definition.test
(call_expression function: (identifier) @name) @reference.call
(call_expression function: (field_expression member: (identifier) @name)) @reference.call
"#;

// Elixir declares everything with macro calls. A function head is the call
// that names it, and ExUnit tests are `test "…" do` calls.
const ELIXIR_TAGS: &str = r#"
((call target: (identifier) @_def (arguments . (alias) @name)) @definition.module
  (#eq? @_def "defmodule"))
((call target: (identifier) @_def (arguments . (alias) @name)) @definition.protocol
  (#eq? @_def "defprotocol"))
((call
  target: (identifier) @_def
  (arguments
    . [
      (identifier) @name
      (call target: (identifier) @name)
      (binary_operator left: [(identifier) @name (call target: (identifier) @name)] operator: "when")
    ])) @definition.function
  (#any-of? @_def "def" "defp" "defdelegate" "defguard" "defguardp" "defn" "defnp"))
((call
  target: (identifier) @_def
  (arguments
    . [
      (identifier) @name
      (call target: (identifier) @name)
      (binary_operator left: [(identifier) @name (call target: (identifier) @name)] operator: "when")
    ])) @definition.macro
  (#any-of? @_def "defmacro" "defmacrop"))
((unary_operator
  operator: "@"
  operand: (call
    target: (identifier) @_type
    (arguments
      (binary_operator
        left: [(identifier) @name (call target: (identifier) @name)]
        operator: "::")))) @definition.type
  (#any-of? @_type "type" "typep" "opaque"))
((call target: (identifier) @_test (arguments . (string) @name)) @definition.test
  (#eq? @_test "test"))
((call target: (identifier) @_use (arguments . (alias) @name)) @reference.module
  (#any-of? @_use "alias" "import" "require" "use"))
((call target: (identifier) @name) @reference.call
  (#not-any-of? @name
    "def" "defp" "defdelegate" "defguard" "defguardp" "defn" "defnp" "defmacro"
    "defmacrop" "defmodule" "defprotocol" "defimpl" "defstruct" "defexception"
    "defoverridable" "alias" "import" "require" "use" "case" "cond" "if" "unless"
    "for" "with" "try" "receive" "quote" "unquote" "unquote_splicing" "raise"
    "reraise" "throw" "super" "fn" "describe" "test" "setup" "setup_all"))
(call target: (dot right: (identifier) @name)) @reference.call
(binary_operator operator: "|>" right: (identifier) @name) @reference.call
"#;

// Methods are named by their first selector keyword, as messages are, and an
// `@implementation` or class extension adds members to the class it names.
const OBJECTIVE_C_TAGS: &str = r#"
(class_interface . (identifier) @name) @definition.class
(protocol_declaration . (identifier) @name) @definition.protocol
(class_interface
  (property_declaration
    (struct_declaration
      (struct_declarator
        [(identifier) @name (pointer_declarator declarator: (identifier) @name)])))
    @definition.property)
(protocol_declaration
  (property_declaration
    (struct_declaration
      (struct_declarator
        [(identifier) @name (pointer_declarator declarator: (identifier) @name)])))
    @definition.property)
(protocol_declaration
  (method_declaration (method_type) . (identifier) @name) @definition.method)
(method_definition (method_type) . (identifier) @name) @definition.method
(method_definition . (identifier) @name) @definition.method
(message_expression receiver: (_) . method: (identifier) @name) @reference.call
"#;

// Pester tests are `It '…' { }` commands.
const POWERSHELL_TAGS: &str = r#"
(function_statement (function_name) @name) @definition.function
(class_statement . (simple_name) @name) @definition.class
(enum_statement . (simple_name) @name) @definition.enum
(class_method_definition (simple_name) @name) @definition.method
(class_property_definition (variable) @name) @definition.property
((command
  command_name: (command_name) @_it
  command_elements: (command_elements . (command_argument_sep) . (_) @name)) @definition.test
  (#any-of? @_it "It" "it" "IT"))
(command command_name: (command_name) @name) @reference.call
(invokation_expression (member_name (simple_name) @name)) @reference.call
"#;

// A Julia signature may carry a return type and a `where` clause around the
// call that names the function.
const JULIA_TAGS: &str = r#"
(module_definition name: (identifier) @name) @definition.module
(struct_definition
  (type_head
    . [
      (identifier) @name
      (parametrized_type_expression . (identifier) @name)
      (binary_expression
        . [(identifier) @name (parametrized_type_expression . (identifier) @name)])
    ])) @definition.struct
(abstract_definition
  (type_head
    . [
      (identifier) @name
      (parametrized_type_expression . (identifier) @name)
      (binary_expression
        . [(identifier) @name (parametrized_type_expression . (identifier) @name)])
    ])) @definition.type
(function_definition
  (signature
    . [
      (call_expression . [(identifier) @name (field_expression (identifier) @name .)])
      (typed_expression
        . (call_expression . [(identifier) @name (field_expression (identifier) @name .)]))
      (where_expression
        . [
          (call_expression . [(identifier) @name (field_expression (identifier) @name .)])
          (typed_expression
            . (call_expression . [(identifier) @name (field_expression (identifier) @name .)]))
        ])
    ])) @definition.function
(assignment
  . [
    (call_expression . [(identifier) @name (field_expression (identifier) @name .)])
    (typed_expression
      . (call_expression . [(identifier) @name (field_expression (identifier) @name .)]))
    (where_expression
      . [
        (call_expression . [(identifier) @name (field_expression (identifier) @name .)])
        (typed_expression
          . (call_expression . [(identifier) @name (field_expression (identifier) @name .)]))
      ])
  ]) @definition.function
(macro_definition (signature . (call_expression . (identifier) @name))) @definition.macro
(const_statement (assignment . (identifier) @name)) @definition.constant
((macrocall_expression
  (macro_identifier (identifier) @_testset)
  (macro_argument_list . (string_literal) @name)) @definition.test
  (#eq? @_testset "testset"))
(call_expression
  . [(identifier) @name (field_expression (identifier) @name .)]) @reference.call
(broadcast_call_expression
  . [(identifier) @name (field_expression (identifier) @name .)]) @reference.call
(macrocall_expression (macro_identifier (identifier) @name)) @reference.call
"#;

// Spock names feature methods with strings, and Gradle registers tasks by name.
const GROOVY_TAGS: &str = r#"
(class_declaration name: (identifier) @name) @definition.class
(interface_declaration name: (identifier) @name) @definition.interface
(trait_declaration name: (identifier) @name) @definition.trait
(enum_declaration name: (identifier) @name) @definition.enum
(class_body (method_declaration name: (identifier) @name) @definition.method)
(class_body (method_declaration name: (quoted_identifier) @name) @definition.test)
(class_body (constructor_declaration name: (identifier) @name) @definition.constructor)
(class_body (field_declaration (variable_declarator name: (identifier) @name)) @definition.field)
(source_file (method_declaration name: (identifier) @name) @definition.function)
((method_invocation
  function: (field_access object: (identifier) @_tasks field: (identifier) @_register)
  arguments: (argument_list . (string_literal) @name)) @definition.task
  (#eq? @_tasks "tasks")
  (#any-of? @_register "register" "create"))
(method_invocation function: (identifier) @name) @reference.call
(method_invocation function: (field_access field: (identifier) @name)) @reference.call
(object_creation_expression (type_identifier) @name) @reference.class
"#;

/// Bitmask covering all 28 [`Grammar`] variants.
pub const ALL_GRAMMARS_MASK: u32 = (1u32 << 28) - 1;

/// Bitmask of the [`Grammar`] variants compiled into this build via Cargo features.
pub const ENABLED_GRAMMARS_MASK: u32 = {
    let mut mask = 0u32;
    if cfg!(feature = "lang-core") {
        mask |= (1 << 0) // JavaScript
            | (1 << 1) // TypeScript
            | (1 << 2) // Tsx
            | (1 << 3) // Python
            | (1 << 4) // Go
            | (1 << 6) // C
            | (1 << 7) // Cpp
            | (1 << 11) // Bash
            | (1 << 12) // Sql
            | (1 << 25) // Vue
            | (1 << 26) // Svelte
            | (1 << 27); // Astro
    }
    if cfg!(feature = "lang-jvm") {
        mask |= (1 << 5) // Java
            | (1 << 13) // Kotlin
            | (1 << 15) // Scala
            | (1 << 24); // Groovy
    }
    if cfg!(feature = "lang-dotnet") {
        mask |= 1 << 8; // CSharp
    }
    if cfg!(feature = "lang-apple") {
        mask |= (1 << 6) // C
            | (1 << 14) // Swift
            | (1 << 21); // ObjectiveC
    }
    if cfg!(feature = "lang-web") {
        mask |= (1 << 9) // Ruby
            | (1 << 10) // Php
            | (1 << 16); // Dart
    }
    if cfg!(feature = "lang-systems") {
        mask |= (1 << 18) // Lua
            | (1 << 19) // Zig
            | (1 << 20) // Elixir
            | (1 << 23); // Julia
    }
    if cfg!(feature = "lang-infra") {
        mask |= (1 << 17) // Hcl
            | (1 << 22); // PowerShell
    }
    mask
};

impl Grammar {
    /// Whether this grammar's Tree-sitter parser is compiled into this build.
    pub const fn is_available(self) -> bool {
        match self {
            Self::JavaScript
            | Self::TypeScript
            | Self::Tsx
            | Self::Python
            | Self::Go
            | Self::Cpp
            | Self::Bash
            | Self::Sql
            | Self::Vue
            | Self::Svelte
            | Self::Astro => cfg!(feature = "lang-core"),
            Self::C => cfg!(any(feature = "lang-core", feature = "lang-apple")),
            Self::Java | Self::Kotlin | Self::Scala | Self::Groovy => cfg!(feature = "lang-jvm"),
            Self::CSharp => cfg!(feature = "lang-dotnet"),
            Self::Swift | Self::ObjectiveC => cfg!(feature = "lang-apple"),
            Self::Ruby | Self::Php | Self::Dart => cfg!(feature = "lang-web"),
            Self::Lua | Self::Zig | Self::Elixir | Self::Julia => cfg!(feature = "lang-systems"),
            Self::Hcl | Self::PowerShell => cfg!(feature = "lang-infra"),
        }
    }

    pub fn for_file(file: &str) -> Option<Self> {
        let path = Path::new(file);
        let raw_ext = path.extension()?.to_str()?;
        let mut buf = [0u8; 12];
        if raw_ext.len() > buf.len() || !raw_ext.is_ascii() {
            return None;
        }
        for (dst, src) in buf.iter_mut().zip(raw_ext.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        let extension = std::str::from_utf8(&buf[..raw_ext.len()]).ok()?;
        Some(match extension {
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "py" | "pyi" => Self::Python,
            "go" => Self::Go,
            "java" => Self::Java,
            "c" | "h" => Self::C,
            "cc" | "cpp" | "cxx" | "hpp" | "hxx" => Self::Cpp,
            "cs" => Self::CSharp,
            "rb" | "rake" => Self::Ruby,
            "php" | "phtml" => Self::Php,
            "sh" | "bash" => Self::Bash,
            "sql" => Self::Sql,
            "kt" | "kts" => Self::Kotlin,
            "swift" => Self::Swift,
            "scala" | "sc" | "sbt" => Self::Scala,
            "dart" => Self::Dart,
            "tf" | "tfvars" | "tofu" | "hcl" => Self::Hcl,
            "lua" => Self::Lua,
            "zig" => Self::Zig,
            "ex" | "exs" => Self::Elixir,
            // Not `.mm`: in Objective-C++ from MMKV, Texture and Realm, this
            // grammar found errors in 209 of 357 files, against 48 of 614 `.m`.
            "m" => Self::ObjectiveC,
            "ps1" | "psm1" => Self::PowerShell,
            "jl" => Self::Julia,
            "groovy" | "gvy" | "gradle" => Self::Groovy,
            "vue" => Self::Vue,
            "svelte" => Self::Svelte,
            "astro" => Self::Astro,
            _ => return None,
        })
    }

    /// The grammar for a file from its name and text: an extensionless script
    /// takes the language its `#!` line names, and Objective-C headers and
    /// sources declare themselves with `@interface` or `#import`. MATLAB and
    /// Octave also use `.m`, so a `.m` file without those markers has none.
    /// Returns `None` when the detected grammar's Cargo feature is disabled.
    pub fn detect(file: &str, text: &str) -> Option<Self> {
        let path = Path::new(file);
        let detected = match Self::for_file(file) {
            Some(Self::C) if path.extension().is_some_and(|e| e == "h") && objective_c(text) => {
                Some(Self::ObjectiveC)
            }
            Some(Self::ObjectiveC) if !objective_c(text) => None,
            None if path.extension().is_none() => {
                if path.file_name().is_some_and(|name| name == "Jenkinsfile") {
                    Some(Self::Groovy)
                } else {
                    Self::for_interpreter(
                        &justless_core::text::Shebang::parse(text.as_bytes())?.program,
                    )
                }
            }
            grammar => grammar,
        };
        detected.filter(|grammar| grammar.is_available())
    }

    /// The grammar for an interpreter a `#!` line names, such as `python3.12`.
    fn for_interpreter(program: &str) -> Option<Self> {
        Some(
            match program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') {
                "sh" | "bash" | "zsh" | "dash" | "ksh" | "ash" => Self::Bash,
                "python" | "pypy" => Self::Python,
                "node" | "nodejs" => Self::JavaScript,
                "deno" | "bun" | "ts-node" | "tsx" => Self::TypeScript,
                "ruby" | "jruby" => Self::Ruby,
                "php" => Self::Php,
                "lua" | "luajit" => Self::Lua,
                "elixir" => Self::Elixir,
                "pwsh" | "powershell" => Self::PowerShell,
                "julia" => Self::Julia,
                "groovy" => Self::Groovy,
                _ => return None,
            },
        )
    }

    /// The language's name in reports such as `map`.
    pub fn name(self) -> &'static str {
        match self {
            Self::JavaScript => "JavaScript",
            Self::TypeScript => "TypeScript",
            Self::Tsx => "TSX",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Java => "Java",
            Self::C => "C",
            Self::Cpp => "C++",
            Self::CSharp => "C#",
            Self::Ruby => "Ruby",
            Self::Php => "PHP",
            Self::Bash => "Bash",
            Self::Sql => "SQL",
            Self::Kotlin => "Kotlin",
            Self::Swift => "Swift",
            Self::Scala => "Scala",
            Self::Dart => "Dart",
            Self::Hcl => "HCL",
            Self::Lua => "Lua",
            Self::Zig => "Zig",
            Self::Elixir => "Elixir",
            Self::ObjectiveC => "Objective-C",
            Self::PowerShell => "PowerShell",
            Self::Julia => "Julia",
            Self::Groovy => "Groovy",
            Self::Vue => "Vue",
            Self::Svelte => "Svelte",
            Self::Astro => "Astro",
        }
    }

    pub fn family(self) -> Self {
        match self {
            Self::TypeScript | Self::Tsx | Self::Vue | Self::Svelte | Self::Astro => {
                Self::JavaScript
            }
            Self::Cpp | Self::ObjectiveC => Self::C,
            // JVM languages call each other's declarations directly.
            Self::Kotlin | Self::Scala | Self::Groovy => Self::Java,
            other => other,
        }
    }

    /// The Tree-sitter language alone, without compiling the tags query, or
    /// `None` when the grammar's Cargo feature is not enabled in this build.
    #[allow(unreachable_patterns)]
    pub fn language(self) -> Option<Language> {
        match self {
            #[cfg(feature = "lang-core")]
            Self::JavaScript => Some(tree_sitter_javascript::LANGUAGE.into()),
            // Components are parsed as the TypeScript in their scripts.
            #[cfg(feature = "lang-core")]
            Self::TypeScript | Self::Vue | Self::Svelte | Self::Astro => {
                Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            }
            #[cfg(feature = "lang-core")]
            Self::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
            #[cfg(feature = "lang-core")]
            Self::Python => Some(tree_sitter_python::LANGUAGE.into()),
            #[cfg(feature = "lang-core")]
            Self::Go => Some(tree_sitter_go::LANGUAGE.into()),
            #[cfg(feature = "lang-jvm")]
            Self::Java => Some(tree_sitter_java::LANGUAGE.into()),
            #[cfg(any(feature = "lang-core", feature = "lang-apple"))]
            Self::C => Some(tree_sitter_c::LANGUAGE.into()),
            #[cfg(feature = "lang-core")]
            Self::Cpp => Some(tree_sitter_cpp::LANGUAGE.into()),
            #[cfg(feature = "lang-dotnet")]
            Self::CSharp => Some(tree_sitter_c_sharp::LANGUAGE.into()),
            #[cfg(feature = "lang-web")]
            Self::Ruby => Some(tree_sitter_ruby::LANGUAGE.into()),
            #[cfg(feature = "lang-web")]
            Self::Php => Some(tree_sitter_php::LANGUAGE_PHP.into()),
            #[cfg(feature = "lang-core")]
            Self::Bash => Some(tree_sitter_bash::LANGUAGE.into()),
            #[cfg(feature = "lang-core")]
            Self::Sql => Some(tree_sitter_sequel::LANGUAGE.into()),
            #[cfg(feature = "lang-jvm")]
            Self::Kotlin => Some(tree_sitter_kotlin_ng::LANGUAGE.into()),
            #[cfg(feature = "lang-apple")]
            Self::Swift => Some(tree_sitter_swift::LANGUAGE.into()),
            #[cfg(feature = "lang-jvm")]
            Self::Scala => Some(tree_sitter_scala::LANGUAGE.into()),
            #[cfg(feature = "lang-web")]
            Self::Dart => Some(tree_sitter_dart::LANGUAGE.into()),
            #[cfg(feature = "lang-infra")]
            Self::Hcl => Some(tree_sitter_hcl::LANGUAGE.into()),
            #[cfg(feature = "lang-systems")]
            Self::Lua => Some(tree_sitter_lua::LANGUAGE.into()),
            #[cfg(feature = "lang-systems")]
            Self::Zig => Some(tree_sitter_zig::LANGUAGE.into()),
            #[cfg(feature = "lang-systems")]
            Self::Elixir => Some(tree_sitter_elixir::LANGUAGE.into()),
            #[cfg(feature = "lang-apple")]
            Self::ObjectiveC => Some(tree_sitter_objc::LANGUAGE.into()),
            #[cfg(feature = "lang-infra")]
            Self::PowerShell => Some(tree_sitter_powershell::LANGUAGE.into()),
            #[cfg(feature = "lang-systems")]
            Self::Julia => Some(tree_sitter_julia::LANGUAGE.into()),
            #[cfg(feature = "lang-jvm")]
            Self::Groovy => Some(dekobon_tree_sitter_groovy::LANGUAGE.into()),
            _ => None,
        }
    }

    fn canonical_query(self) -> Self {
        match self {
            Self::Vue | Self::Svelte | Self::Astro => Self::TypeScript,
            other => other,
        }
    }

    #[allow(unreachable_patterns)]
    fn tags_source(self) -> String {
        let base = match self {
            #[cfg(feature = "lang-core")]
            Self::JavaScript => tree_sitter_javascript::TAGS_QUERY,
            #[cfg(feature = "lang-core")]
            Self::TypeScript | Self::Tsx | Self::Vue | Self::Svelte | Self::Astro => {
                tree_sitter_typescript::TAGS_QUERY
            }
            #[cfg(feature = "lang-core")]
            Self::Python => tree_sitter_python::TAGS_QUERY,
            #[cfg(feature = "lang-core")]
            Self::Go => tree_sitter_go::TAGS_QUERY,
            #[cfg(feature = "lang-jvm")]
            Self::Java => tree_sitter_java::TAGS_QUERY,
            #[cfg(any(feature = "lang-core", feature = "lang-apple"))]
            Self::C => tree_sitter_c::TAGS_QUERY,
            #[cfg(feature = "lang-core")]
            Self::Cpp => tree_sitter_cpp::TAGS_QUERY,
            Self::CSharp => CSHARP_TAGS,
            #[cfg(feature = "lang-web")]
            Self::Ruby => tree_sitter_ruby::TAGS_QUERY,
            #[cfg(feature = "lang-web")]
            Self::Php => tree_sitter_php::TAGS_QUERY,
            Self::Bash => {
                "
                (function_definition name: (word) @name) @definition.function
                (command name: (command_name (word) @name)) @reference.call"
            }
            Self::Sql => SQL_TAGS,
            Self::Kotlin => KOTLIN_TAGS,
            Self::Swift => SWIFT_TAGS,
            Self::Scala => SCALA_TAGS,
            Self::Dart => DART_TAGS,
            Self::Hcl => HCL_TAGS,
            Self::Lua => LUA_TAGS,
            Self::Zig => ZIG_TAGS,
            Self::Elixir => ELIXIR_TAGS,
            Self::ObjectiveC => OBJECTIVE_C_TAGS,
            Self::PowerShell => POWERSHELL_TAGS,
            Self::Julia => JULIA_TAGS,
            Self::Groovy => GROOVY_TAGS,
            _ => "",
        };
        let mut tags = base.to_owned();
        #[cfg(feature = "lang-core")]
        if matches!(
            self,
            Self::TypeScript | Self::Tsx | Self::Vue | Self::Svelte | Self::Astro
        ) {
            tags.push_str(tree_sitter_javascript::TAGS_QUERY);
            tags.push_str(
                "\n(type_alias_declaration name: (_) @name) @definition.type
                (enum_declaration name: (_) @name) @definition.enum
                (class_declaration name: (type_identifier) @name) @definition.class
                (property_signature
                  name: (property_identifier) @name
                  type: (type_annotation [
                    (function_type)
                    (parenthesized_type (function_type))
                  ])) @definition.method\n",
            );
        }
        if self.family() == Self::JavaScript {
            tags.push_str(JS_TEST_TAGS);
        }
        if self == Self::Ruby {
            tags.push_str(RUBY_TEST_TAGS);
        }
        if self == Self::Php {
            tags.push_str(
                "\n(nullsafe_member_call_expression name: (name) @name) @reference.call\n",
            );
        }
        if matches!(self, Self::C | Self::Cpp | Self::ObjectiveC) {
            tags.push_str(
                "\n(call_expression function: (identifier) @name) @reference.call
                (call_expression function: (field_expression field: (field_identifier) @name)) @reference.call\n",
            );
        }
        // `class B : public A, ns::C, Base<T>, ns::Base<A, B>` names its bases,
        // not the template arguments or namespaces around them. Also capture
        // nested/template out-of-line method definitions, `using` type aliases,
        // and qualified/template calls.
        if self == Self::Cpp {
            tags.push_str(
                "\n(base_class_clause [
                  (type_identifier) @name
                  (template_type name: (type_identifier) @name)
                  (qualified_identifier name: [
                    (type_identifier) @name
                    (template_type name: (type_identifier) @name)
                    (qualified_identifier name: [
                      (type_identifier) @name
                      (template_type name: (type_identifier) @name)
                    ])
                  ])
                ]) @reference.implementation
                (alias_declaration name: (type_identifier) @name) @definition.type
                (function_declarator declarator: (qualified_identifier scope: (template_type) name: (identifier) @name)) @definition.method
                (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (identifier) @name))) @definition.method
                (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (identifier) @name)))) @definition.method
                (call_expression function: (field_expression field: (template_method name: (field_identifier) @name))) @reference.call
                (call_expression function: (field_expression field: (qualified_identifier name: (identifier) @name))) @reference.call
                (call_expression function: (template_function name: (identifier) @name)) @reference.call
                (call_expression function: (qualified_identifier name: (identifier) @name)) @reference.call
                (call_expression function: (qualified_identifier name: (qualified_identifier name: (identifier) @name))) @reference.call
                (call_expression function: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (identifier) @name)))) @reference.call
                (call_expression function: (qualified_identifier name: (template_function name: (identifier) @name))) @reference.call
                (call_expression function: (qualified_identifier name: (qualified_identifier name: (template_function name: (identifier) @name)))) @reference.call
                (call_expression function: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (template_function name: (identifier) @name))))) @reference.call\n",
            );
        }
        #[cfg(any(feature = "lang-core", feature = "lang-apple"))]
        if self == Self::ObjectiveC {
            tags.push_str(tree_sitter_c::TAGS_QUERY);
        }
        tags
    }

    /// Compiled Tree-sitter language and tags query, cached once per grammar
    /// for the life of the process so repeated `Parsers::default()` calls never
    /// recompile queries.
    fn compiled(self) -> anyhow::Result<&'static CompiledQuery> {
        macro_rules! cached {
            ($variant:ident) => {{
                static CACHE: LazyLock<Result<CompiledQuery, String>> =
                    LazyLock::new(|| CompiledQuery::compile(Grammar::$variant));
                &*CACHE
            }};
        }
        let entry = match self {
            Self::JavaScript => cached!(JavaScript),
            Self::TypeScript | Self::Vue | Self::Svelte | Self::Astro => {
                cached!(TypeScript)
            }
            Self::Tsx => cached!(Tsx),
            Self::Python => cached!(Python),
            Self::Go => cached!(Go),
            Self::Java => cached!(Java),
            Self::C => cached!(C),
            Self::Cpp => cached!(Cpp),
            Self::CSharp => cached!(CSharp),
            Self::Ruby => cached!(Ruby),
            Self::Php => cached!(Php),
            Self::Bash => cached!(Bash),
            Self::Sql => cached!(Sql),
            Self::Kotlin => cached!(Kotlin),
            Self::Swift => cached!(Swift),
            Self::Scala => cached!(Scala),
            Self::Dart => cached!(Dart),
            Self::Hcl => cached!(Hcl),
            Self::Lua => cached!(Lua),
            Self::Zig => cached!(Zig),
            Self::Elixir => cached!(Elixir),
            Self::ObjectiveC => cached!(ObjectiveC),
            Self::PowerShell => cached!(PowerShell),
            Self::Julia => cached!(Julia),
            Self::Groovy => cached!(Groovy),
        };
        entry.as_ref().map_err(|error| anyhow::anyhow!("{error}"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Definition {
    #[serde(skip)]
    pub bytes: std::ops::Range<usize>,
    /// Where the declaration itself starts, after decorators that `bytes`
    /// reaches back to.
    #[serde(skip)]
    pub signature_start: usize,
    #[serde(skip)]
    pub header_end: usize,
    pub name: String,
    pub kind: String,
    pub path: String,
    pub start: usize,
    pub end: usize,
    pub declaration: usize,
    pub test: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reference {
    pub name: String,
    pub from: Option<usize>,
    pub line: usize,
    pub kind: Kind,
    /// The type the name is a member of, where the source says so: the
    /// declared type of a TypeScript call's receiver, as `Svc` for
    /// `svc.run()` with `svc: Svc`, or the qualifier of a C# type name, as
    /// `Outer` for `Outer.Inner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualifier: Option<String>,
    /// The definition of this file the name binds to, where its scope says
    /// so: a Python function's own nested `def`, or a C# type nested in an
    /// enclosing type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Import {
    pub path: String,
    pub line: usize,
    pub bindings: BTreeMap<String, String>,
    /// True for JS/TS `export ... from './mod'` re-exports.
    #[serde(default)]
    pub reexport: bool,
    /// True for wildcard imports/re-exports (`export * from './mod'`,
    /// `from pkg import *`, Go `import . "pkg"`, Ruby `require_relative`).
    #[serde(default)]
    pub wildcard: bool,
    /// Local namespace alias (`import * as ns`, `export * as ns`, Python
    /// `import pkg.mod [as m]`, Go `import [alias] "mod/pkg"`, `const ns = require(...)`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

impl Import {
    /// Clean normalized module stem for display or alias/barrel matching:
    /// strips leading `./`, path-alias prefixes (`@/`, `~/`, `#/`), trailing
    /// `/index` barrel segments, and JS/TS file extensions.
    pub fn module_stem(&self) -> String {
        normalize_js_module_stem(&self.path)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Route {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<HttpMethod>,
    pub path: String,
    pub handler: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Facts {
    #[serde(skip)]
    pub import_ranges: Vec<std::ops::Range<usize>>,
    pub grammar: Grammar,
    pub lines: usize,
    pub definitions: Vec<Definition>,
    pub references: Vec<Reference>,
    pub imports: Vec<Import>,
    pub routes: Vec<Route>,
}

/// Converts a Next.js App Router route handler file path (e.g.
/// `app/api/orders/[id]/route.ts` or `src/app/(admin)/api/orders/route.tsx`)
/// into its normalized HTTP route template (`/api/orders/:param`).
pub fn nextjs_route_path(file: &str) -> Option<String> {
    let norm = normalized_rel_path(file);
    let parts: Vec<&str> = norm.split('/').collect();
    let (&last, prefix_parts) = parts.split_last()?;
    if !matches!(
        last,
        "route.ts" | "route.tsx" | "route.js" | "route.jsx" | "route.mts" | "route.mjs"
    ) {
        return None;
    }
    let app_idx = prefix_parts.iter().rposition(|&seg| seg == "app")?;
    let mut route_segments = Vec::new();
    for &seg in &prefix_parts[app_idx + 1..] {
        // Skip Next.js route groups `(group)` and parallel slots `@slot`.
        if (seg.starts_with('(') && seg.ends_with(')')) || seg.starts_with('@') {
            continue;
        }
        route_segments.push(seg);
    }
    if route_segments.is_empty() {
        return Some("/".to_owned());
    }
    let raw = format!("/{}", route_segments.join("/"));
    normalize_route_template(&raw)
}

struct RawDef<'a> {
    name: &'a str,
    node: Node<'a>,
    name_node: Node<'a>,
    kind: &'static str,
}

struct RawRef<'a> {
    name: &'a str,
    node: Node<'a>,
    name_node: Node<'a>,
    kind: Kind,
}

enum CaptureRole {
    Ignore,
    Name,
    Definition(Box<str>),
    Reference(Kind),
}

struct CompiledQuery {
    language: Language,
    query: Query,
    name_index: Option<u32>,
    capture_roles: Vec<CaptureRole>,
}

impl CompiledQuery {
    fn compile(grammar: Grammar) -> Result<Self, String> {
        let Some(language) = grammar.language() else {
            return Err(format!(
                "{} grammar is not enabled in this build",
                grammar.name()
            ));
        };
        let tags = grammar.tags_source();
        let query = Query::new(&language, &tags).map_err(|error| error.to_string())?;
        let name_index = query.capture_index_for_name("name");
        let capture_roles = query
            .capture_names()
            .iter()
            .map(|&name| {
                if name == "name" {
                    CaptureRole::Name
                } else if let Some(kind) = name.strip_prefix("definition.") {
                    CaptureRole::Definition(kind.into())
                } else if name.starts_with("reference.") {
                    let kind = match name {
                        "reference.call" | "reference.send" => Kind::Call,
                        "reference.table" => Kind::Data,
                        _ => Kind::Reference,
                    };
                    CaptureRole::Reference(kind)
                } else {
                    CaptureRole::Ignore
                }
            })
            .collect();
        Ok(Self {
            language,
            query,
            name_index,
            capture_roles,
        })
    }
}

#[derive(Default)]
pub struct Parsers {
    parser: Option<Parser>,
    language: Option<Grammar>,
    cursor: Option<QueryCursor>,
}

impl Parsers {
    pub fn parse(&mut self, grammar: Grammar, source: &str) -> anyhow::Result<Facts> {
        let (syntax, text) = match grammar {
            Grammar::Vue | Grammar::Svelte | Grammar::Astro => {
                let (text, jsx) =
                    justless_core::components::scripts(source, grammar == Grammar::Astro);
                (
                    if jsx {
                        Grammar::Tsx
                    } else {
                        Grammar::TypeScript
                    },
                    text,
                )
            }
            Grammar::ObjectiveC => (grammar, blank_bare_macros(source)),
            _ => return self.parse_text(grammar, source),
        };
        let mut facts = self.parse_text(syntax, &text)?;
        facts.grammar = grammar;
        Ok(facts)
    }

    fn parse_text(&mut self, grammar: Grammar, source: &str) -> anyhow::Result<Facts> {
        let compiled = grammar.compiled()?;
        let canonical = grammar.canonical_query();
        let parser = self.parser.get_or_insert_with(Parser::new);
        if self.language != Some(canonical) {
            self.language = None;
            parser.set_language(&compiled.language)?;
            self.language = Some(canonical);
        }
        // PostgreSQL dollar-quoted FUNCTION/PROCEDURE bodies often hold PL/pgSQL
        // or multi-statement SQL that tree-sitter-sequel truncates or errors on.
        // Scan them once (fast-path skipped when `$` is absent), mask their
        // interior with equal-byte-length valid SQL for Tree-sitter so trailing
        // DDL parses cleanly, then restore exact spans and body table refs.
        let sql_routines = if grammar == Grammar::Sql && source.contains('$') {
            scan_sql_dollar_routines(source)
        } else {
            Vec::new()
        };
        let masked_sql = (!sql_routines.is_empty())
            .then(|| mask_sql_dollar_bodies(source, &sql_routines))
            .flatten();
        let parse_input = masked_sql.as_deref().unwrap_or(source);
        let tree = parser
            .parse(parse_input, None)
            .ok_or_else(|| anyhow::anyhow!("parse cancelled"))?;
        let query = &compiled.query;
        let roles = &compiled.capture_roles;
        let mut definitions = Vec::new();
        let mut references = Vec::new();
        if let Some(name_index) = compiled.name_index {
            let cursor = self.cursor.get_or_insert_with(QueryCursor::new);
            let mut matches = cursor.matches(query, tree.root_node(), parse_input.as_bytes());
            while let Some(matched) = matches.next() {
                let Some(name) = matched.captures.iter().find(|cap| cap.index == name_index) else {
                    continue;
                };
                let name_text = text(name.node, source);
                if name_text.is_empty() {
                    continue;
                }
                for capture in matched.captures {
                    match &roles[capture.index as usize] {
                        CaptureRole::Definition(kind) => {
                            definitions.push(RawDef {
                                name: name_text,
                                node: capture.node,
                                name_node: name.node,
                                kind,
                            });
                        }
                        CaptureRole::Reference(kind) => {
                            references.push(RawRef {
                                name: name_text,
                                node: capture.node,
                                name_node: name.node,
                                kind: *kind,
                            });
                        }
                        CaptureRole::Ignore | CaptureRole::Name => {}
                    }
                }
            }
        }
        definitions.sort_by_key(|tag| {
            (
                tag.node.start_byte(),
                std::cmp::Reverse(tag.node.end_byte()),
                tag.name_node.start_byte(),
            )
        });
        definitions.dedup_by_key(|tag| tag.name_node.byte_range());
        definitions.retain(|tag| {
            type_extension(grammar, tag.node, source).is_none()
                // A Pester `It` names its test with a string, not a parameter.
                && (grammar != Grammar::PowerShell
                    || tag.kind != "test"
                    || literal(tag.name).is_some())
                // Zig `const mod = @import(...)` declarations are module imports.
                && (grammar != Grammar::Zig || !zig_is_import_decl(tag.node, source))
        });
        if grammar == Grammar::Cpp {
            cpp_drop_redundant_prototypes(&mut definitions, source);
        }
        let mut facts = Facts {
            import_ranges: Vec::new(),
            grammar,
            lines: source.lines().count().max(1),
            definitions: Vec::with_capacity(definitions.len() + sql_routines.len()),
            references: Vec::with_capacity(references.len()),
            imports: Vec::new(),
            routes: Vec::new(),
        };
        let mut def_spans = Vec::with_capacity(definitions.len() + sql_routines.len());
        // The owner is the latest earlier definition that ends no sooner and
        // spans other bytes. One that ends sooner, or spans the same bytes,
        // never owns a later definition that this one does not own first, so a
        // stack of the open ones finds each owner without rescanning them all.
        let mut open: Vec<usize> = Vec::new();
        for (id, definition) in definitions.iter().enumerate() {
            let RawDef {
                node,
                name_node,
                name,
                kind: raw_kind,
            } = definition;
            // Declarators that share one statement are siblings, not owners.
            while let Some(&top) = open.last() {
                let owner = definitions[top].node;
                if owner.end_byte() < node.end_byte() || owner.byte_range() == node.byte_range() {
                    open.pop();
                } else {
                    break;
                }
            }
            let parent = open.last().copied();
            open.push(id);
            let (name, kind) = match (grammar, *raw_kind) {
                (Grammar::Sql, "type") if sql_create_type_is_enum(*node) => {
                    (sql_name(name), "enum")
                }
                (Grammar::Sql, kind) => (sql_name(name), kind),
                (Grammar::Hcl, "block") => (hcl_block_name(*node, name, source), *name),
                (Grammar::Hcl, kind) => (format!("local.{name}"), kind),
                (Grammar::Zig, "constant") => (name.to_string(), zig_container(*node)),
                (Grammar::Zig, "function")
                    if parent.is_some_and(|p| {
                        matches!(
                            facts.definitions[p].kind.as_str(),
                            "struct" | "enum" | "union" | "opaque"
                        )
                    }) =>
                {
                    (name.to_string(), "method")
                }
                (Grammar::Cpp, "function")
                    if parent.is_some_and(|p| facts.definitions[p].kind == "class") =>
                {
                    (name.to_string(), "method")
                }
                // Dart spells the unnamed constructor `Type.new`.
                (Grammar::Dart, "constructor") if name_node.prev_named_sibling().is_none() => {
                    ("new".to_owned(), "constructor")
                }
                // PowerShell constructors are methods named after their class,
                // and callers reach them as `[Type]::new()`.
                (Grammar::PowerShell, "method")
                    if parent.is_some_and(|parent| definitions[parent].name == *name) =>
                {
                    ("new".to_owned(), "constructor")
                }
                (Grammar::PowerShell, "property") => {
                    (name.trim_start_matches('$').to_owned(), "property")
                }
                // `function global:Get-Item` defines `Get-Item` in the global scope.
                (Grammar::PowerShell, "function") => (
                    name.rsplit_once(':')
                        .map_or(*name, |(_, name)| name)
                        .to_owned(),
                    "function",
                ),
                (Grammar::Groovy, "task") => (literal(name).unwrap_or(name).to_owned(), "task"),
                // `new Type(…)` names the class, so the constructor takes
                // Dart's name for it rather than shadowing the class.
                (Grammar::Groovy | Grammar::CSharp, "constructor") => {
                    ("new".to_owned(), "constructor")
                }
                // Test calls and blocks are named by their quoted description,
                // which cannot collide with the function under test.
                (_, "test") => (format!("\"{}\"", literal(name).unwrap_or(name)), "test"),
                (_, kind) => (name.to_string(), kind),
            };
            let extension = matches!(
                grammar,
                Grammar::Swift | Grammar::Scala | Grammar::ObjectiveC
            )
            .then(|| {
                std::iter::successors(node.parent(), Node::parent).find_map(|ancestor| {
                    Some((ancestor, type_extension(grammar, ancestor, source)?))
                })
            })
            .flatten();
            let go_owner = (grammar == Grammar::Go && node.kind() == "method_declaration")
                .then(|| go_method_receiver(*node, source).map(|(_, ty)| ty))
                .flatten();
            let cpp_owner = (grammar == Grammar::Cpp && node.kind() == "function_declarator")
                .then(|| cpp_qualified_owner(*node, source))
                .flatten();
            let owner = match (parent, extension, go_owner, cpp_owner) {
                (Some(parent), Some((extension, extended)), _, _)
                    if definitions[parent].node.start_byte() <= extension.start_byte()
                        && extension.end_byte() <= definitions[parent].node.end_byte() =>
                {
                    Some(format!("{}::{extended}", facts.definitions[parent].path))
                }
                (Some(parent), _, _, _) => Some(facts.definitions[parent].path.clone()),
                (None, Some((_, extended)), _, _) => Some(extended),
                (None, None, Some(go_ty), _) => Some(go_ty),
                (None, None, None, Some(cpp_ty)) => Some(cpp_ty),
                (None, None, None, None) => None,
            };
            let path = owner.map_or_else(|| name.clone(), |owner| format!("{owner}::{name}"));
            // C# names a type nested in another the way code outside spells
            // it, `Outer.Inner`, so it neither shadows nor is shadowed by a
            // namespace's own `Inner`.
            let name = match parent {
                Some(parent)
                    if grammar == Grammar::CSharp
                        && CSHARP_NESTED_TYPES.contains(&kind)
                        && CSHARP_TYPE_OWNERS
                            .contains(&facts.definitions[parent].kind.as_str()) =>
                {
                    format!("{}.{name}", facts.definitions[parent].name)
                }
                _ => name,
            };
            let callable = matches!(kind, "function" | "method");
            let test = kind == "test"
                || match grammar {
                    Grammar::Python => name.starts_with("test_"),
                    Grammar::Go => name
                        .strip_prefix("Test")
                        .is_some_and(|suffix| suffix.starts_with(char::is_uppercase)),
                    Grammar::Java | Grammar::Kotlin | Grammar::Scala | Grammar::Groovy => {
                        callable && test_annotation(*node, source)
                    }
                    Grammar::CSharp => callable && csharp_test_attribute(*node, source),
                    Grammar::ObjectiveC => kind == "method" && name.starts_with("test"),
                    // XCTest runs methods named test…; Swift Testing marks them @Test.
                    Grammar::Swift => {
                        (kind == "method" && name.starts_with("test"))
                            || (callable && test_annotation(*node, source))
                    }
                    _ => false,
                };
            let extent = declaration_extent(*node, *name_node);
            let body = node.child_by_field_name("body").or_else(|| {
                node.child_by_field_name("value")?
                    .child_by_field_name("body")
            });
            let header_end = if grammar == Grammar::Python {
                let mut cursor = node.walk();
                node.children(&mut cursor)
                    .find(|child| child.kind() == ":")
                    .map(|colon| colon.end_byte())
            } else if kind == "test"
                && matches!(
                    node.kind(),
                    "call_expression"
                        | "function_call"
                        | "call"
                        | "command"
                        | "macrocall_expression"
                )
            {
                // A test call's header is the line that names it.
                source[name_node.end_byte()..extent.end_byte()]
                    .find('\n')
                    .map(|offset| name_node.end_byte() + offset)
            } else {
                None
            };
            let span_end = if matches!(grammar, Grammar::C | Grammar::Cpp | Grammar::ObjectiveC)
                && extent.kind() == "function_definition"
            {
                extent.end_byte()
            } else {
                node.end_byte()
            };
            def_spans.push((node.start_byte(), span_end));
            let mut header_end = header_end.unwrap_or_else(|| {
                body.or_else(|| extent.child_by_field_name("body"))
                    .or_else(|| header_boundary(grammar, extent))
                    .map(|boundary| boundary.start_byte())
                    .or_else(|| value_initializer_end(*node, *name_node, extent, kind, source))
                    .unwrap_or(extent.end_byte())
            });
            // An HCL local whose value could be a credential keeps its name and lines
            // but not its signature, as in a config outline of HCL.
            if grammar == Grammar::Hcl
                && kind == "local"
                && crate::config_outline::hcl_assignment_is_sensitive(
                    source.get(name_node.byte_range()).unwrap_or_default(),
                    source
                        .get(extent.start_byte()..header_end)
                        .unwrap_or_default(),
                )
            {
                header_end = name_node.end_byte();
            }
            facts.definitions.push(Definition {
                bytes: decorated_start(extent)..extent.end_byte(),
                signature_start: extent.start_byte(),
                header_end,
                name,
                path,
                kind: kind.to_owned(),
                start: extent.start_position().row + 1,
                end: last_line(extent),
                declaration: name_node.start_position().row + 1,
                test,
            });
        }
        if !sql_routines.is_empty() {
            merge_sql_dollar_routines(&mut facts.definitions, &mut def_spans, &sql_routines);
        }
        let is_sql = grammar == Grammar::Sql;
        let sql_has_error = is_sql && tree.root_node().has_error();
        let sql_tokens = (is_sql
            && (sql_has_error
                || source
                    .as_bytes()
                    .windows(10)
                    .any(|w| w.eq_ignore_ascii_case(b"references"))))
        .then(|| tokenize_sql_body(source));
        let mut recovered_decl_spans = Vec::new();
        if sql_has_error && let Some(tokens) = sql_tokens.as_deref() {
            recover_sql_ddl_definitions(
                source,
                tokens,
                &mut facts.definitions,
                &mut def_spans,
                &mut recovered_decl_spans,
            );
        }
        // Walk once before reference resolution to gather imports, import
        // ranges, in-file route prefixes, HCL refs, and embedded SQL so
        // namespace qualifiers and bottom-up router prefixes are known upfront.
        let mut hcl_nodes = Vec::new();
        let mut elixir_extra_refs = Vec::new();
        let mut route_prefixes = RoutePrefixes::default();
        let mut route_nodes = Vec::new();
        let mut embedded_queries = Vec::new();
        let is_hcl = grammar == Grammar::Hcl;
        let is_elixir = grammar == Grammar::Elixir;
        let is_kotlin = grammar == Grammar::Kotlin;
        let has_routes = matches!(
            grammar.family(),
            Grammar::Python
                | Grammar::JavaScript
                | Grammar::Go
                | Grammar::Java
                | Grammar::CSharp
                | Grammar::Ruby
                | Grammar::Php
        );
        walk(tree.root_node(), |node| {
            let kind = node.kind();
            if matches!(
                kind,
                "import_statement"
                    | "import_from_statement"
                    | "import_declaration"
                    | "preproc_include"
                    | "using_directive"
                    | "namespace_use_declaration"
                    | "import_or_export"
            ) || (is_kotlin && kind == "import" && node.is_named())
                || import_like(grammar, kind, node, source)
            {
                facts.import_ranges.push(node.byte_range());
            }
            if is_hcl && kind == "variable_expr" {
                hcl_nodes.push(node);
            }
            if is_elixir && kind == "call" {
                elixir_collect_multi_alias_refs(node, source, &mut elixir_extra_refs);
            }
            collect_module_imports(grammar, kind, node, source, &mut facts.imports);
            if has_routes {
                collect_route_prefix(grammar, kind, node, source, &mut route_prefixes);
                if is_route_candidate(grammar, kind) {
                    route_nodes.push(node);
                }
            }
            if !is_sql && let Some(sql) = embedded_sql(kind, node, source) {
                embedded_queries.push((
                    sql,
                    parent_symbol(&def_spans, node.byte_range()),
                    node.start_position().row,
                ));
            }
        });
        let imported_qualifiers: HashSet<String> = facts
            .imports
            .iter()
            .flat_map(|imp| {
                imp.namespace
                    .iter()
                    .cloned()
                    .chain(imp.bindings.keys().cloned())
            })
            .collect();

        // Deduplicate references in O(1) without cloning owned strings per lookup.
        let mut seen: HashSet<ReferenceKey<'_>> = HashSet::with_capacity(references.len());
        // Where a call names the function it defines, as Elixir and Julia
        // heads do, the name is the definition, not a call to it.
        let mut declared = HashSet::with_capacity(definitions.len());
        for tag in &definitions {
            declared.insert((tag.name_node.start_byte(), tag.name_node.end_byte()));
        }
        for span in recovered_decl_spans {
            declared.insert(span);
        }
        let python = grammar == Grammar::Python;
        let csharp = grammar == Grammar::CSharp;
        let def_by_node: HashMap<usize, usize> = if python {
            definitions
                .iter()
                .enumerate()
                .map(|(id, tag)| (tag.node.id(), id))
                .collect()
        } else {
            HashMap::new()
        };
        let type_env = FileTypeEnv::build(grammar, tree.root_node(), source);
        let mut python_scopes = HashMap::new();
        for tag in references {
            if declared.contains(&(tag.name_node.start_byte(), tag.name_node.end_byte()))
                || (grammar == Grammar::Elixir && module_attribute(tag.node))
            {
                continue;
            }
            let kind = tag.kind;
            let mut qualifier = None;
            let mut target = None;
            if python && kind == Kind::Call {
                match python_binding(tag.name_node, source, &mut python_scopes) {
                    PyBinding::Free => {
                        qualifier = polyglot_call_qualifier(
                            grammar,
                            tag.name_node,
                            source,
                            &imported_qualifiers,
                            &type_env,
                        );
                    }
                    // A parameter or local variable: no definition is called.
                    PyBinding::Variable => continue,
                    PyBinding::Definition(node) => target = def_by_node.get(&node).copied(),
                }
            } else if kind == Kind::Call {
                qualifier = polyglot_call_qualifier(
                    grammar,
                    tag.name_node,
                    source,
                    &imported_qualifiers,
                    &type_env,
                );
            } else if csharp && kind == Kind::Reference {
                let nested = |name: &str| {
                    csharp_nested_target(
                        &facts.definitions,
                        &def_spans,
                        tag.node.byte_range(),
                        name,
                    )
                };
                match csharp_qualifier(tag.name_node, source) {
                    // `Deep.Leaf` inside `Outer` names `Outer.Deep.Leaf`.
                    Some(spelled) => {
                        let (first, rest) = spelled
                            .split_once('.')
                            .map_or((spelled.as_str(), ""), |(first, rest)| (first, rest));
                        qualifier = Some(match nested(first) {
                            Some(id) if rest.is_empty() => facts.definitions[id].name.clone(),
                            Some(id) => format!("{}.{rest}", facts.definitions[id].name),
                            None => spelled.clone(),
                        });
                    }
                    None => target = nested(tag.name),
                }
            }
            let name = if is_sql || kind == Kind::Data {
                sql_name_cow(tag.name)
            } else {
                Cow::Borrowed(tag.name)
            };
            let line = tag.name_node.start_position().row + 1;
            let from = parent_symbol(&def_spans, tag.node.byte_range());
            let key = (kind as u8, line, from, name, qualifier, target);
            if !seen.contains(&key) {
                let owned = key.3.as_ref().to_owned();
                let qualifier = key.4.clone();
                seen.insert(key);
                facts.references.push(Reference {
                    qualifier,
                    target,
                    name: owned,
                    from,
                    line,
                    kind,
                });
            }
        }
        for routine in &sql_routines {
            let from = parent_symbol(&def_spans, routine.full_range.clone());
            let body = &source[routine.body_content_range.clone()];
            for (kind, target_name, line) in extract_sql_body_refs(body, routine.body_start_line) {
                let key = (kind as u8, line, from, Cow::Owned(target_name), None, None);
                if !seen.contains(&key) {
                    let owned = key.3.as_ref().to_owned();
                    seen.insert(key);
                    facts.references.push(Reference {
                        qualifier: None,
                        target: None,
                        name: owned,
                        from,
                        line,
                        kind,
                    });
                }
            }
        }
        if let Some(tokens) = sql_tokens.as_deref() {
            extract_sql_supplemental_refs(
                tokens,
                sql_has_error,
                &def_spans,
                &mut facts.references,
                &mut seen,
            );
        }
        for node in hcl_nodes {
            if let Some(name) = hcl_reference(node, source) {
                let line = node.start_position().row + 1;
                let from = parent_symbol(&def_spans, node.byte_range());
                let key = (
                    Kind::Reference as u8,
                    line,
                    from,
                    Cow::Owned(name),
                    None,
                    None,
                );
                if !seen.contains(&key) {
                    let owned = key.3.as_ref().to_owned();
                    seen.insert(key);
                    facts.references.push(Reference {
                        qualifier: None,
                        target: None,
                        name: owned,
                        from,
                        line,
                        kind: Kind::Reference,
                    });
                }
            }
        }
        for (name, line, range) in elixir_extra_refs {
            let from = parent_symbol(&def_spans, range);
            let key = (
                Kind::Reference as u8,
                line,
                from,
                Cow::Owned(name),
                None,
                None,
            );
            if !seen.contains(&key) {
                let owned = key.3.as_ref().to_owned();
                seen.insert(key);
                facts.references.push(Reference {
                    qualifier: None,
                    target: None,
                    name: owned,
                    from,
                    line,
                    kind: Kind::Reference,
                });
            }
        }
        if has_routes {
            let mut seen_routes: HashSet<(Option<HttpMethod>, String, usize)> = HashSet::new();
            for node in route_nodes {
                extract_routes(
                    grammar,
                    node,
                    source,
                    &imported_qualifiers,
                    &type_env,
                    &route_prefixes,
                    &mut facts.definitions,
                    &mut def_spans,
                    &mut facts.routes,
                    &mut seen_routes,
                    &mut facts.references,
                    &mut seen,
                );
            }
        }
        for (sql, from, row) in embedded_queries {
            // Embedded statements use the same table extractor as SQL files.
            if let Ok(embedded) = self.parse(Grammar::Sql, sql) {
                facts.references.extend(
                    embedded
                        .references
                        .into_iter()
                        .filter(|reference| reference.kind == Kind::Data)
                        .map(|reference| Reference {
                            from,
                            line: row + reference.line,
                            ..reference
                        }),
                );
            }
        }
        Ok(facts)
    }
}

// Some tag queries capture a declarator rather than the declaration that owns
// its type, modifiers and body. Never widen a multi-declarator statement.
fn declaration_extent<'a>(mut node: Node<'a>, name: Node<'a>) -> Node<'a> {
    if node.kind() == "property_declaration" {
        let mut cursor = node.walk();
        let mut count = 0usize;
        let mut matched = None;
        for child in node.named_children(&mut cursor) {
            if child.kind() == "property_element" {
                count += 1;
                if child.start_byte() <= name.start_byte() && name.end_byte() <= child.end_byte() {
                    matched = Some(child);
                }
            }
        }
        if count > 1
            && let Some(property) = matched
        {
            return property;
        }
    }
    while let Some(parent) = node.parent() {
        let widen = match parent.kind() {
            "export_statement" | "decorated_definition" => {
                parent.named_child_count() == 1
                    || parent.child_by_field_name("definition") == Some(node)
                    || parent.child_by_field_name("declaration") == Some(node)
            }
            "function_definition" | "pointer_declarator" | "reference_declarator" => {
                parent.child_by_field_name("declarator") == Some(node)
            }
            "declaration" | "field_declaration" => {
                let mut cursor = parent.walk();
                let mut declarators = parent.children_by_field_name("declarator", &mut cursor);
                declarators.next() == Some(node) && declarators.next().is_none()
            }
            "lexical_declaration" | "variable_declaration" => {
                matches!(node.kind(), "variable_declarator" | "assignment_statement")
                    && parent.named_child_count() == 1
            }
            _ => false,
        };
        if !widen {
            break;
        }
        node = parent;
    }
    node
}

// TypeScript keeps a class member's decorators as preceding siblings in the
// class body rather than inside the member, so the span reaches back to them.
fn decorated_start(node: Node<'_>) -> usize {
    let mut start = node.start_byte();
    let mut sibling = node.prev_named_sibling();
    while let Some(previous) = sibling {
        match previous.kind() {
            "decorator" => start = previous.start_byte(),
            "comment" => {}
            _ => break,
        }
        sibling = previous.prev_named_sibling();
    }
    start
}

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.byte_range()).unwrap_or("")
}

// Grammars without a body field still need a signature that stops before the
// declaration's body.
fn header_boundary(grammar: Grammar, node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    match grammar {
        Grammar::Go => match node.kind() {
            "type_spec" => {
                let ty = node.child_by_field_name("type")?;
                let mut ty_cursor = ty.walk();
                match ty.kind() {
                    "struct_type" => ty
                        .named_children(&mut ty_cursor)
                        .find(|child| child.kind() == "field_declaration_list"),
                    "interface_type" => ty
                        .children(&mut ty_cursor)
                        .find(|child| child.kind() == "{"),
                    _ => None,
                }
            }
            _ => None,
        },
        Grammar::Elixir => node
            .named_children(&mut cursor)
            .find(|child| child.kind() == "do_block"),
        Grammar::PowerShell => node.children(&mut cursor).find(|child| child.kind() == "{"),
        Grammar::ObjectiveC => node.children(&mut cursor).find(|child| {
            matches!(
                child.kind(),
                "compound_statement"
                    | "method_declaration"
                    | "property_declaration"
                    | "implementation_definition"
                    | "instance_variables"
                    | "@end"
                    | "@optional"
                    | "@required"
            )
        }),
        // The signature, type head or module name comes first.
        Grammar::Julia => matches!(
            node.kind(),
            "function_definition"
                | "macro_definition"
                | "struct_definition"
                | "abstract_definition"
                | "module_definition"
        )
        .then(|| node.named_child(1))
        .flatten(),
        Grammar::Groovy => node.child_by_field_name("closure"),
        Grammar::CSharp if node.kind() == "property_declaration" => {
            node.child_by_field_name("accessors")
        }
        _ => header_block(grammar, node),
    }
}

fn header_block(grammar: Grammar, node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    let mut children = node.named_children(&mut cursor);
    match grammar {
        Grammar::Kotlin | Grammar::Hcl | Grammar::Zig => {
            children.find_map(|child| match child.kind() {
                "class_body" | "enum_class_body" | "function_body" | "block_start" | "block" => {
                    Some(child)
                }
                "struct_declaration" | "enum_declaration" | "union_declaration" => {
                    let mut cursor = child.walk();
                    child
                        .children(&mut cursor)
                        .find(|brace| brace.kind() == "{")
                }
                _ => None,
            })
        }
        _ => None,
    }
}

/// For multi-line or long (>80-byte) value/type-alias declarations without a
/// block body, stop the outline header before the top-level `=` so large object,
/// array, or union initializers don't flood outlines while short single-line
/// constants and aliases keep their value.
fn value_initializer_end(
    node: Node<'_>,
    name_node: Node<'_>,
    extent: Node<'_>,
    kind: &str,
    source: &str,
) -> Option<usize> {
    if !matches!(
        kind,
        "type" | "constant" | "variable" | "property" | "field" | "local"
    ) {
        return None;
    }
    let fragment = source.get(extent.start_byte()..extent.end_byte())?;
    if !fragment.contains('\n') && fragment.len() <= 80 {
        return None;
    }
    let find_eq = |container: Node<'_>| {
        let mut cursor = container.walk();
        container
            .children(&mut cursor)
            .find(|child| child.kind() == "=" && child.start_byte() >= name_node.end_byte())
            .map(|eq| eq.start_byte())
    };
    let mut current = Some(name_node);
    while let Some(ancestor) = current {
        if let Some(pos) = find_eq(ancestor) {
            return Some(pos);
        }
        if ancestor == extent || ancestor == node {
            break;
        }
        current = ancestor.parent();
    }
    find_eq(node).or_else(|| (extent != node).then(|| find_eq(extent)).flatten())
}

// Swift extensions and Scala companion objects add members to a type declared
// beside them, as Rust impl blocks do. They are owners, not symbols, so a
// query for the type stays unambiguous.
fn type_extension(grammar: Grammar, node: Node<'_>, source: &str) -> Option<String> {
    let name = match (grammar, node.kind()) {
        // `@implementation Type`, a category `@interface Type (Name)` and a
        // class extension `@interface Type ()`.
        (Grammar::ObjectiveC, "class_implementation") => Some(text(node.named_child(0)?, source)),
        (Grammar::ObjectiveC, "class_interface") => {
            let mut cursor = node.walk();
            let extends = node.child_by_field_name("category").is_some()
                || node.children(&mut cursor).any(|child| child.kind() == "(");
            extends.then_some(text(node.named_child(0)?, source))
        }
        (Grammar::Swift, "class_declaration") => {
            (node.child_by_field_name("declaration_kind")?.kind() == "extension")
                .then_some(text(node.child_by_field_name("name")?, source))
        }
        (Grammar::Scala, "object_definition") => {
            let name = text(node.child_by_field_name("name")?, source);
            let scope = node.parent()?;
            let mut cursor = scope.walk();
            let companion = scope.named_children(&mut cursor).any(|sibling| {
                matches!(
                    sibling.kind(),
                    "class_definition" | "trait_definition" | "enum_definition"
                ) && sibling
                    .child_by_field_name("name")
                    .is_some_and(|other| text(other, source) == name)
            });
            companion.then_some(name)
        }
        _ => None,
    };
    name.map(str::to_owned)
}

// JUnit, kotlin.test, ScalaTest's JUnit runner and Swift Testing mark tests
// with an annotation or attribute named Test, ParameterizedTest and so on.
fn is_test_annotation_node(annotation: Node<'_>, source: &str) -> bool {
    matches!(
        annotation.kind(),
        "annotation" | "marker_annotation" | "attribute"
    ) && text(annotation, source)
        .trim_start_matches('@')
        .split(|c: char| c == '(' || c.is_whitespace())
        .next()
        .and_then(|name| name.rsplit('.').next())
        .is_some_and(|name| name.ends_with("Test"))
}

fn test_annotation(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() == "modifiers" {
            let mut mod_cursor = child.walk();
            if child
                .named_children(&mut mod_cursor)
                .any(|annotation| is_test_annotation_node(annotation, source))
            {
                return true;
            }
        } else if is_test_annotation_node(child, source) {
            return true;
        }
    }
    false
}

// xUnit (`[Fact]`, `[Theory]`), NUnit (`[Test]`, `[TestCase]`) and MSTest
// (`[TestMethod]`, `[DataTestMethod]`) attributes on C# methods.
fn csharp_test_attribute(node: Node<'_>, source: &str) -> bool {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.kind() != "attribute_list" {
            continue;
        }
        let mut attr_cursor = child.walk();
        for attr in child.named_children(&mut attr_cursor) {
            if attr.kind() != "attribute" {
                continue;
            }
            let Some(name_node) = attr.child_by_field_name("name") else {
                continue;
            };
            let raw = text(name_node, source);
            let short = raw
                .rsplit(['.', ':'])
                .next()
                .unwrap_or(raw)
                .split('<')
                .next()
                .unwrap_or(raw);
            let short = short.strip_suffix("Attribute").unwrap_or(short);
            if matches!(
                short,
                "Fact"
                    | "Theory"
                    | "Test"
                    | "TestMethod"
                    | "TestCase"
                    | "TestCaseSource"
                    | "DataTestMethod"
            ) {
                return true;
            }
        }
    }
    false
}

// Terraform addresses: `aws_s3_bucket.logs`, `data.T.N`, `var.x`, `module.y`.
// Other top-level blocks join their type and labels the same way.
fn hcl_block_name(node: Node<'_>, kind: &str, source: &str) -> String {
    let mut out = String::new();
    match kind {
        "resource" => {}
        "variable" => out.push_str("var"),
        other => out.push_str(other),
    }
    let mut cursor = node.walk();
    for child in node
        .named_children(&mut cursor)
        .filter(|child| child.kind() != "comment")
        .skip(1)
        .take_while(|child| matches!(child.kind(), "string_lit" | "identifier"))
    {
        let label = text(child, source);
        let label = label
            .strip_prefix('"')
            .and_then(|label| label.strip_suffix('"'))
            .unwrap_or(label);
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(label);
    }
    if out.is_empty() {
        out.push_str(kind);
    }
    out
}

fn hcl_reference(node: Node<'_>, source: &str) -> Option<String> {
    let root = text(node, source);
    let width = match root {
        "count" | "each" | "self" | "path" | "terraform" => return None,
        "data" | "ephemeral" => 3,
        _ => 2,
    };
    let mut parts = [root, "", ""];
    let mut count = 1usize;
    let mut next = node.next_named_sibling();
    while count < width {
        while let Some(candidate) = next
            && candidate.kind() == "comment"
        {
            next = candidate.next_named_sibling();
        }
        let Some(attribute) = next.filter(|next| next.kind() == "get_attr") else {
            break;
        };
        let mut attr_cursor = attribute.walk();
        let ident = attribute
            .named_children(&mut attr_cursor)
            .find(|child| child.kind() == "identifier")?;
        parts[count] = text(ident, source);
        count += 1;
        next = attribute.next_named_sibling();
    }
    if count != width {
        return None;
    }
    let total_len: usize = parts[..count].iter().map(|p| p.len()).sum::<usize>() + (count - 1);
    let mut out = String::with_capacity(total_len);
    for (idx, part) in parts[..count].iter().enumerate() {
        if idx > 0 {
            out.push('.');
        }
        out.push_str(part);
    }
    Some(out)
}

fn hcl_module_source<'a>(node: Node<'_>, source: &'a str) -> Option<(&'a str, usize)> {
    let mut cursor = node.walk();
    let mut children = node
        .named_children(&mut cursor)
        .filter(|child| child.kind() != "comment");
    let kind_node = children.next()?;
    if kind_node.kind() != "identifier" || text(kind_node, source) != "module" {
        return None;
    }
    let body = children.find(|child| child.kind() == "body")?;
    let mut body_cursor = body.walk();
    for attr in body
        .named_children(&mut body_cursor)
        .filter(|child| child.kind() == "attribute")
    {
        let mut attr_cursor = attr.walk();
        let mut key = None;
        let mut expr = None;
        for child in attr.named_children(&mut attr_cursor) {
            if key.is_none() && child.kind() == "identifier" {
                key = Some(child);
            } else if expr.is_none() && child.kind() == "expression" {
                expr = Some(child);
                break;
            }
        }
        let Some(key) = key else {
            continue;
        };
        if text(key, source) != "source" {
            continue;
        }
        let Some(expr) = expr else {
            continue;
        };
        let raw = text(expr, source).trim();
        let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
        if (inner.starts_with("./") || inner.starts_with("../"))
            && !inner.contains("${")
            && !inner.contains("%{")
        {
            return Some((inner, attr.start_position().row + 1));
        }
    }
    None
}

fn zig_container(node: Node<'_>) -> &'static str {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .find_map(|child| match child.kind() {
            "struct_declaration" => Some("struct"),
            "enum_declaration" => Some("enum"),
            "union_declaration" => Some("union"),
            "opaque_declaration" => Some("opaque"),
            "error_set_declaration" => Some("error"),
            _ => None,
        })
        .unwrap_or("constant")
}

/// Whether an Elixir node sits in a module attribute such as `@spec` or
/// `@doc`, whose calls are type and documentation syntax.
fn module_attribute(node: Node<'_>) -> bool {
    std::iter::successors(Some(node), Node::parent).any(|ancestor| {
        ancestor.kind() == "unary_operator"
            && ancestor
                .child_by_field_name("operator")
                .is_some_and(|operator| operator.kind() == "@")
    })
}

/// Import statements that a grammar spells as ordinary calls or commands, so
/// outlines can show them as imports.
fn import_like(grammar: Grammar, kind: &str, node: Node<'_>, source: &str) -> bool {
    match (grammar, kind) {
        (
            Grammar::JavaScript
            | Grammar::TypeScript
            | Grammar::Tsx
            | Grammar::Vue
            | Grammar::Svelte
            | Grammar::Astro,
            "export_statement",
        ) => node.child_by_field_name("source").is_some(),
        (Grammar::Elixir, "call") => node.child_by_field_name("target").is_some_and(|target| {
            matches!(text(target, source), "alias" | "import" | "require" | "use")
        }),
        (Grammar::PowerShell, "command") => {
            node.child_by_field_name("command_name")
                .is_some_and(|name| {
                    let name = text(name, source);
                    name.eq_ignore_ascii_case("using") || name.eq_ignore_ascii_case("Import-Module")
                })
        }
        (Grammar::Zig, "using_namespace_declaration") => true,
        (Grammar::Zig, "variable_declaration") => zig_is_import_decl(node, source),
        (Grammar::Julia, "using_statement") | (Grammar::ObjectiveC, "module_import") => true,
        _ => false,
    }
}

/// Whether C-family source is Objective-C: a header or source that declares a
/// class or protocol, or imports with `#import` or `@import`.
fn objective_c(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        [
            "@interface",
            "@implementation",
            "@protocol",
            "#import",
            "@import",
        ]
        .iter()
        .any(|marker| line.starts_with(marker))
    })
}

/// Objective-C headers wrap declarations in lines that are a bare macro, such
/// as `NS_ASSUME_NONNULL_BEGIN`, which the grammar cannot place. Spaces keep
/// every offset.
fn blank_bare_macros(source: &str) -> String {
    let mut blanked = String::with_capacity(source.len());
    for line in source.split_inclusive('\n') {
        let code = line.trim();
        let (name, arguments) = code.split_at(code.find('(').unwrap_or(code.len()));
        let bare = name.contains('_')
            && name.starts_with(|c: char| c.is_ascii_uppercase())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
            && (arguments.is_empty() || (arguments.ends_with(')') && !arguments.contains(';')));
        if bare {
            blanked.extend(
                line.chars()
                    .map(|c| if c == '\n' || c == '\r' { c } else { ' ' }),
            );
        } else {
            blanked.push_str(line);
        }
    }
    blanked
}

fn last_line(node: Node<'_>) -> usize {
    let end = node.end_position();
    (end.row + usize::from(end.column != 0)).max(node.start_position().row + 1)
}

fn parent_symbol(spans: &[(usize, usize)], range: std::ops::Range<usize>) -> Option<usize> {
    let end = spans.partition_point(|&(start, _)| start <= range.start);
    (0..end).rev().find(|&id| spans[id].1 >= range.end)
}

/// What makes a reference a separate one: its kind, line, owner and name, and
/// the type or definition its receiver or scope binds it to, so two calls of
/// one name on a line stay apart when they mean different definitions.
type ReferenceKey<'a> = (
    u8,
    usize,
    Option<usize>,
    Cow<'a, str>,
    Option<String>,
    Option<usize>,
);

/// What a name called bare inside a Python function is bound to there.
#[derive(Clone, Copy)]
enum PyBinding {
    /// Nothing in an enclosing function binds it: the module's or an import's.
    Free,
    /// A nested `def` or `class` of an enclosing function, by node id.
    Definition(usize),
    /// A parameter or another local variable, which no definition stands for.
    Variable,
}

/// The names one Python function, lambda or comprehension binds.
#[derive(Default)]
struct PyScope {
    variables: HashSet<String>,
    definitions: Vec<(String, usize, usize)>,
    imports: HashSet<String>,
    globals: HashSet<String>,
    nonlocals: HashSet<String>,
}

impl PyScope {
    fn of(scope: Node<'_>, source: &str) -> Self {
        let mut bindings = Self::default();
        match scope.kind() {
            "function_definition" | "lambda" => {
                if let Some(parameters) = scope.child_by_field_name("parameters") {
                    let mut cursor = parameters.walk();
                    for parameter in parameters.named_children(&mut cursor) {
                        py_pattern_names(parameter, source, &mut bindings.variables);
                    }
                }
                if let Some(body) = scope.child_by_field_name("body") {
                    bindings.collect(body, source);
                }
            }
            _ => {
                let mut cursor = scope.walk();
                for clause in scope.named_children(&mut cursor) {
                    if clause.kind() == "for_in_clause"
                        && let Some(left) = clause.child_by_field_name("left")
                    {
                        py_pattern_names(left, source, &mut bindings.variables);
                    }
                }
            }
        }
        bindings
    }

    /// Collects what the statements under `root` bind in this scope, leaving
    /// out the insides of the functions, classes, lambdas and comprehensions
    /// nested there, which are scopes of their own.
    fn collect(&mut self, root: Node<'_>, source: &str) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            let field = |name| node.child_by_field_name(name);
            match node.kind() {
                "function_definition" | "class_definition" => {
                    if let Some(name) = field("name") {
                        let name = text(name, source).to_owned();
                        self.definitions.push((name, node.start_byte(), node.id()));
                    }
                    continue;
                }
                "lambda"
                | "list_comprehension"
                | "set_comprehension"
                | "dictionary_comprehension"
                | "generator_expression" => continue,
                "assignment" | "augmented_assignment" | "for_statement" => {
                    if let Some(left) = field("left") {
                        py_pattern_names(left, source, &mut self.variables);
                    }
                }
                "named_expression" => {
                    if let Some(name) = field("name") {
                        py_pattern_names(name, source, &mut self.variables);
                    }
                }
                "as_pattern" | "except_clause" => {
                    if let Some(alias) = field("alias") {
                        py_pattern_names(alias, source, &mut self.variables);
                    }
                }
                "global_statement" | "nonlocal_statement" => {
                    let names = if node.kind() == "global_statement" {
                        &mut self.globals
                    } else {
                        &mut self.nonlocals
                    };
                    let mut cursor = node.walk();
                    for name in node.named_children(&mut cursor) {
                        names.insert(text(name, source).to_owned());
                    }
                    continue;
                }
                "import_statement" | "import_from_statement" => {
                    let mut cursor = node.walk();
                    for name in node.children_by_field_name("name", &mut cursor) {
                        let bound = match name.kind() {
                            "aliased_import" => name.child_by_field_name("alias"),
                            _ => Some(name),
                        };
                        if let Some(bound) = bound {
                            let bound = text(bound, source);
                            // `import a.b` binds `a`, `from m import a` binds `a`.
                            let bound = if node.kind() == "import_statement" {
                                bound.split('.').next().unwrap_or(bound)
                            } else {
                                bound
                            };
                            self.imports.insert(bound.trim().to_owned());
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let mut cursor = node.walk();
            stack.extend(node.named_children(&mut cursor));
        }
    }

    fn lookup(&self, name: &str, at: usize) -> Option<PyBinding> {
        if self.globals.contains(name) {
            return Some(PyBinding::Free);
        }
        if self.nonlocals.contains(name) {
            return None;
        }
        if self.variables.contains(name) {
            return Some(PyBinding::Variable);
        }
        let defined = self
            .definitions
            .iter()
            .filter(|(defined, ..)| defined == name);
        // The latest `def` before the call, as the function body runs.
        if let Some(&(_, _, id)) = defined
            .clone()
            .rfind(|&&(_, start, _)| start < at)
            .or_else(|| defined.clone().next())
        {
            return Some(PyBinding::Definition(id));
        }
        self.imports.contains(name).then_some(PyBinding::Free)
    }
}

/// The names a Python parameter or assignment target binds: `x`, `x=1`,
/// `x: int`, `*args`, `**kw`, `a, b`, `[a, *rest]`; not `obj.x` or `xs[0]`.
fn py_pattern_names(node: Node<'_>, source: &str, names: &mut HashSet<String>) {
    match node.kind() {
        "identifier" => {
            names.insert(text(node, source).to_owned());
        }
        "default_parameter" | "typed_default_parameter" => {
            if let Some(name) = node.child_by_field_name("name") {
                py_pattern_names(name, source, names);
            }
        }
        "as_pattern_target" if node.named_child_count() == 0 => {
            names.insert(text(node, source).to_owned());
        }
        "typed_parameter"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "tuple_pattern"
        | "list_pattern"
        | "pattern_list"
        | "as_pattern_target"
        | "parenthesized_expression" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() != "type" {
                    py_pattern_names(child, source, names);
                }
            }
        }
        _ => {}
    }
}

/// Python's scoping for a bare call such as `helper()`: a name a function
/// binds anywhere in its body, or as a parameter, is that function's own, and
/// so it stays in functions nested inside unless they bind it again. Class
/// bodies do not enclose their methods, and `global` and `nonlocal` hand the
/// name to the module or to the next function out.
fn python_binding(
    name_node: Node<'_>,
    source: &str,
    scopes: &mut HashMap<usize, PyScope>,
) -> PyBinding {
    let Some(call) = name_node.parent().filter(|call| {
        call.kind() == "call" && call.child_by_field_name("function") == Some(name_node)
    }) else {
        return PyBinding::Free;
    };
    let name = text(name_node, source);
    let mut child = call;
    while let Some(scope) = child.parent() {
        let inside = match scope.kind() {
            // Defaults, annotations and decorators run in the scope outside.
            "function_definition" | "lambda" => scope.child_by_field_name("body") == Some(child),
            // So does a comprehension's first iterable.
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {
                let mut cursor = scope.walk();
                let first = scope
                    .named_children(&mut cursor)
                    .find(|clause| clause.kind() == "for_in_clause");
                first != Some(child)
            }
            _ => false,
        };
        if inside
            && let Some(binding) = scopes
                .entry(scope.id())
                .or_insert_with(|| PyScope::of(scope, source))
                .lookup(name, name_node.start_byte())
        {
            return binding;
        }
        child = scope;
    }
    PyBinding::Free
}

/// Outcome of looking up a local variable or parameter binding in enclosing
/// scopes: distinguishes an unannotated local (which shadows outer names) from
/// an unbound identifier (which may be a namespace import or class name).
enum BindingLookup<T = String> {
    Typed(T),
    UntypedLocal,
    NotBound,
}

const MAX_RECEIVER_DEPTH: u8 = 4;
const MAX_TYPE_UNWRAP_DEPTH: u8 = 8;

/// Inserts `(key, Some(val))` into `map`; if `key` already exists with a
/// different value, marks it `None` (ambiguous) so lookups fail closed.
fn insert_unique<K: Eq + std::hash::Hash, V: Eq>(map: &mut HashMap<K, Option<V>>, key: K, val: V) {
    match map.entry(key) {
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(Some(val));
        }
        std::collections::hash_map::Entry::Occupied(mut entry) => {
            if entry.get().as_ref() != Some(&val) {
                entry.insert(None);
            }
        }
    }
}

/// Pre-indexed per-file type environment used for bounded same-file return,
/// field, superclass, and embedding resolution across polyglot languages.
enum FileTypeEnv {
    None,
    JsTs(JsTsFileEnv),
    Python(PyFileEnv),
    Go(GoFileEnv),
    Java(JavaFileEnv),
    Kotlin(KotlinFileEnv),
    CSharp(CSharpFileEnv),
    Swift(SwiftFileEnv),
    Dart(DartFileEnv),
    Ruby(RubyFileEnv),
    Php(PhpFileEnv),
    Cpp(CppFileEnv),
    Zig(ZigFileEnv),
    Elixir(ElixirFileEnv),
}

impl FileTypeEnv {
    fn build(grammar: Grammar, root: Node<'_>, source: &str) -> Self {
        match grammar {
            Grammar::JavaScript
            | Grammar::TypeScript
            | Grammar::Tsx
            | Grammar::Vue
            | Grammar::Svelte
            | Grammar::Astro => Self::JsTs(JsTsFileEnv::build(root, source)),
            Grammar::Python => Self::Python(PyFileEnv::build(root, source)),
            Grammar::Go => Self::Go(GoFileEnv::build(root, source)),
            Grammar::Java => Self::Java(JavaFileEnv::build(root, source)),
            Grammar::Kotlin => Self::Kotlin(KotlinFileEnv::build(root, source)),
            Grammar::CSharp => Self::CSharp(CSharpFileEnv::build(root, source)),
            Grammar::Swift => Self::Swift(SwiftFileEnv::build(root, source)),
            Grammar::Dart => Self::Dart(DartFileEnv::build(root, source)),
            Grammar::Ruby => Self::Ruby(RubyFileEnv::build(root, source)),
            Grammar::Php => Self::Php(PhpFileEnv::build(root, source)),
            Grammar::C | Grammar::Cpp => Self::Cpp(CppFileEnv::build(root, source)),
            Grammar::Zig => Self::Zig(ZigFileEnv::build(root, source)),
            Grammar::Elixir => Self::Elixir(ElixirFileEnv::build(root, source)),
            _ => Self::None,
        }
    }
}

/// Extracts `(receiver_var_name, receiver_type_name)` from a Go
/// `method_declaration` such as `func (s *Server) Save()` or
/// `func (s *Store[T]) Get()`, stripping `*`, parens, and generic type args.
fn go_method_receiver(node: Node<'_>, source: &str) -> Option<(Option<String>, String)> {
    if node.kind() != "method_declaration" {
        return None;
    }
    let receiver = node.child_by_field_name("receiver")?;
    let mut cursor = receiver.walk();
    let param = receiver
        .named_children(&mut cursor)
        .find(|child| child.kind() == "parameter_declaration")?;
    let var_name = param
        .child_by_field_name("name")
        .map(|name| text(name, source).to_owned());
    let ty_node = param.child_by_field_name("type")?;
    let ty_name = go_receiver_type_name(ty_node, source)?;
    Some((var_name, ty_name))
}

fn go_receiver_type_name(mut node: Node<'_>, source: &str) -> Option<String> {
    loop {
        match node.kind() {
            "pointer_type" | "parenthesized_type" => node = node.named_child(0)?,
            "generic_type" => {
                node = node
                    .child_by_field_name("type")
                    .or_else(|| node.named_child(0))?;
            }
            "type_identifier" => return Some(text(node, source).to_owned()),
            _ => return None,
        }
    }
}

/// Resolves the receiver qualifier (owning type or imported namespace) for a
/// method or qualified call across polyglot languages. Returns `None` when the
/// receiver is untyped or ambiguous so callers stay marked `inferred: true`.
fn polyglot_call_qualifier(
    grammar: Grammar,
    name_node: Node<'_>,
    source: &str,
    imported_qualifiers: &HashSet<String>,
    type_env: &FileTypeEnv,
) -> Option<String> {
    match (grammar, type_env) {
        (
            Grammar::JavaScript
            | Grammar::TypeScript
            | Grammar::Tsx
            | Grammar::Vue
            | Grammar::Svelte
            | Grammar::Astro,
            FileTypeEnv::JsTs(env),
        ) => {
            let ctx = JsCtx {
                source,
                imported_qualifiers,
                env,
            };
            js_ts_receiver_type(name_node, ctx)
        }
        (Grammar::Python, FileTypeEnv::Python(env)) => {
            let ctx = PyCtx {
                source,
                imported_qualifiers,
                env,
            };
            py_receiver_type(name_node, ctx)
        }
        (Grammar::Go, FileTypeEnv::Go(env)) => {
            let ctx = GoCtx {
                source,
                imported_qualifiers,
                env,
            };
            go_receiver_type(name_node, ctx)
        }
        (Grammar::Java, FileTypeEnv::Java(env)) => {
            java_receiver_type(name_node, JavaCtx { source, env })
        }
        (Grammar::Kotlin, FileTypeEnv::Kotlin(env)) => {
            kotlin_receiver_type(name_node, KotlinCtx { source, env })
        }
        (Grammar::CSharp, FileTypeEnv::CSharp(env)) => {
            csharp_call_receiver_type(name_node, CSharpCtx { source, env })
        }
        (Grammar::Swift, FileTypeEnv::Swift(env)) => {
            swift_receiver_type(name_node, SwiftCtx { source, env })
        }
        (Grammar::Php, FileTypeEnv::Php(env)) => {
            php_receiver_type(name_node, PhpCtx { source, env })
        }
        (Grammar::Ruby, FileTypeEnv::Ruby(env)) => {
            ruby_receiver_type(name_node, RubyCtx { source, env })
        }
        (Grammar::Dart, FileTypeEnv::Dart(env)) => {
            dart_receiver_type(name_node, DartCtx { source, env })
        }
        (Grammar::C | Grammar::Cpp, FileTypeEnv::Cpp(env)) => {
            cpp_receiver_type(name_node, CppCtx { source, env })
        }
        (Grammar::Zig, FileTypeEnv::Zig(env)) => zig_receiver_type(
            name_node,
            ZigCtx {
                source,
                imported_qualifiers,
                env,
            },
        ),
        (Grammar::Elixir, FileTypeEnv::Elixir(env)) => {
            elixir_receiver_type(name_node, ElixirCtx { source, env })
        }
        _ => None,
    }
}

fn is_upper_ident(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_uppercase())
}

// ---------------------------------------------------------------------------
// JS / TS receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum TsType {
    Named(String),
    Collection(String),
}

impl TsType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            Self::Collection(_) => None,
        }
    }

    fn element_type(&self) -> Option<&str> {
        match self {
            Self::Collection(elem) => Some(elem),
            Self::Named(_) => None,
        }
    }
}

#[derive(Default)]
struct JsTsFileEnv {
    fn_returns: HashMap<String, Option<TsType>>,
    member_returns: HashMap<(String, String), Option<TsType>>,
    member_fields: HashMap<(String, String), Option<TsType>>,
}

#[derive(Clone, Copy)]
struct JsCtx<'a> {
    source: &'a str,
    imported_qualifiers: &'a HashSet<String>,
    env: &'a JsTsFileEnv,
}

impl JsTsFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        // Pass 1: top-level function / const-arrow return types.
        let mut cursor = root.walk();
        for stmt in root.named_children(&mut cursor) {
            let mut decl = stmt;
            for _ in 0..4 {
                match decl.kind() {
                    "export_statement" => {
                        let Some(inner) = decl.child_by_field_name("declaration") else {
                            break;
                        };
                        decl = inner;
                    }
                    "ambient_declaration" => {
                        let Some(inner) = decl.named_child(0) else {
                            break;
                        };
                        decl = inner;
                    }
                    _ => break,
                }
            }
            match decl.kind() {
                "function_declaration"
                | "function_signature"
                | "generator_function_declaration" => {
                    if let Some(name) = decl
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = decl
                            .child_by_field_name("return_type")
                            .and_then(|r| ts_type_from_node(r, source, None, MAX_TYPE_UNWRAP_DEPTH))
                    {
                        insert_unique(&mut env.fn_returns, name.to_owned(), ret);
                    }
                }
                "lexical_declaration" | "variable_declaration" => {
                    let mut vcur = decl.walk();
                    for item in decl.named_children(&mut vcur) {
                        if item.kind() != "variable_declarator" {
                            continue;
                        }
                        let Some(name_node) = item
                            .child_by_field_name("name")
                            .filter(|n| n.kind() == "identifier")
                        else {
                            continue;
                        };
                        let name = text(name_node, source);
                        if name.is_empty() {
                            continue;
                        }
                        let ret = item
                            .child_by_field_name("value")
                            .filter(|v| {
                                matches!(v.kind(), "arrow_function" | "function_expression")
                            })
                            .and_then(|v| v.child_by_field_name("return_type"))
                            .and_then(|r| ts_type_from_node(r, source, None, MAX_TYPE_UNWRAP_DEPTH))
                            .or_else(|| {
                                item.child_by_field_name("type")
                                    .and_then(|ann| ts_function_type_return(ann, source, None))
                            });
                        if let Some(ret) = ret {
                            insert_unique(&mut env.fn_returns, name.to_owned(), ret);
                        }
                    }
                }
                _ => {}
            }
        }

        // Pass 2: classes, interfaces, and object-type aliases anywhere in the file.
        walk(root, |node| match node.kind() {
            "class_declaration" | "abstract_class_declaration" | "class" => {
                let Some(owner) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                let Some(body) = node.child_by_field_name("body") else {
                    return;
                };
                env.collect_class_members(owner, body, source);
            }
            "interface_declaration" => {
                let Some(owner) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                let Some(body) = node.child_by_field_name("body") else {
                    return;
                };
                env.collect_object_members(owner, body, source);
            }
            "type_alias_declaration" => {
                let Some(owner) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                let Some(mut val) = node.child_by_field_name("value") else {
                    return;
                };
                while val.kind() == "parenthesized_type" {
                    let Some(inner) = val.named_child(0) else {
                        return;
                    };
                    val = inner;
                }
                if val.kind() == "object_type" {
                    env.collect_object_members(owner, val, source);
                }
            }
            _ => {}
        });

        env
    }

    fn collect_class_members(&mut self, owner: &str, body: Node<'_>, source: &str) {
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            match member.kind() {
                "public_field_definition" | "field_definition" => {
                    let Some(prop) = member
                        .child_by_field_name("name")
                        .or_else(|| member.child_by_field_name("property"))
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                    else {
                        continue;
                    };
                    if let Some(ann) = member.child_by_field_name("type") {
                        if let Some(ret) = ts_function_type_return(ann, source, Some(owner)) {
                            insert_unique(
                                &mut self.member_returns,
                                (owner.to_owned(), prop.to_owned()),
                                ret,
                            );
                        } else if let Some(ty) =
                            ts_type_from_node(ann, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                        {
                            insert_unique(
                                &mut self.member_fields,
                                (owner.to_owned(), prop.to_owned()),
                                ty,
                            );
                        }
                    } else if let Some(val) = member.child_by_field_name("value") {
                        if matches!(val.kind(), "arrow_function" | "function_expression") {
                            if let Some(ret) =
                                val.child_by_field_name("return_type").and_then(|r| {
                                    ts_type_from_node(r, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                                })
                            {
                                insert_unique(
                                    &mut self.member_returns,
                                    (owner.to_owned(), prop.to_owned()),
                                    ret,
                                );
                            }
                        } else if let Some(ty) = js_simple_value_type(val, source, Some(owner)) {
                            insert_unique(
                                &mut self.member_fields,
                                (owner.to_owned(), prop.to_owned()),
                                ty,
                            );
                        }
                    }
                }
                "method_definition" | "abstract_method_signature" | "method_signature" => {
                    let Some(mname) = member
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                    else {
                        continue;
                    };
                    if mname == "constructor" {
                        let mut ctor_params: HashMap<&str, TsType> = HashMap::new();
                        if let Some(params) = member.child_by_field_name("parameters") {
                            let mut pcur = params.walk();
                            for param in params.named_children(&mut pcur) {
                                let pat = param.child_by_field_name("pattern");
                                let ty = param.child_by_field_name("type").and_then(|ann| {
                                    ts_type_from_node(
                                        ann,
                                        source,
                                        Some(owner),
                                        MAX_TYPE_UNWRAP_DEPTH,
                                    )
                                });
                                if let (Some(pat), Some(ty)) = (pat, &ty)
                                    && pat.kind() == "identifier"
                                {
                                    let pname = text(pat, source);
                                    ctor_params.insert(pname, ty.clone());
                                    let is_prop = {
                                        let mut marks = param.walk();
                                        param.children(&mut marks).any(|mark| {
                                            matches!(
                                                mark.kind(),
                                                "accessibility_modifier" | "readonly"
                                            )
                                        })
                                    };
                                    if is_prop {
                                        insert_unique(
                                            &mut self.member_fields,
                                            (owner.to_owned(), pname.to_owned()),
                                            ty.clone(),
                                        );
                                    }
                                }
                            }
                        }
                        if let Some(ctor_body) = member.child_by_field_name("body") {
                            walk(ctor_body, |stmt| {
                                if stmt.kind() != "assignment_expression" {
                                    return;
                                }
                                let (Some(left), Some(right)) = (
                                    stmt.child_by_field_name("left"),
                                    stmt.child_by_field_name("right"),
                                ) else {
                                    return;
                                };
                                if left.kind() == "member_expression"
                                    && left
                                        .child_by_field_name("object")
                                        .is_some_and(|o| o.kind() == "this")
                                    && let Some(prop) = left
                                        .child_by_field_name("property")
                                        .map(|p| text(p, source))
                                        .filter(|p| !p.is_empty())
                                {
                                    let ty = js_simple_value_type(right, source, Some(owner))
                                        .or_else(|| {
                                            (right.kind() == "identifier")
                                                .then(|| {
                                                    ctor_params.get(text(right, source)).cloned()
                                                })
                                                .flatten()
                                        });
                                    if let Some(ty) = ty {
                                        insert_unique(
                                            &mut self.member_fields,
                                            (owner.to_owned(), prop.to_owned()),
                                            ty,
                                        );
                                    }
                                }
                            });
                        }
                    } else if let Some(ret) =
                        member.child_by_field_name("return_type").and_then(|r| {
                            ts_type_from_node(r, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                        })
                    {
                        if js_method_is_getter(member) {
                            insert_unique(
                                &mut self.member_fields,
                                (owner.to_owned(), mname.to_owned()),
                                ret,
                            );
                        } else {
                            insert_unique(
                                &mut self.member_returns,
                                (owner.to_owned(), mname.to_owned()),
                                ret,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_object_members(&mut self, owner: &str, body: Node<'_>, source: &str) {
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            match member.kind() {
                "method_signature" => {
                    if let Some(mname) = member
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = member.child_by_field_name("return_type").and_then(|r| {
                            ts_type_from_node(r, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                        })
                    {
                        insert_unique(
                            &mut self.member_returns,
                            (owner.to_owned(), mname.to_owned()),
                            ret,
                        );
                    }
                }
                "property_signature" => {
                    let Some(prop) = member
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                    else {
                        continue;
                    };
                    let Some(ann) = member.child_by_field_name("type") else {
                        continue;
                    };
                    if let Some(ret) = ts_function_type_return(ann, source, Some(owner)) {
                        insert_unique(
                            &mut self.member_returns,
                            (owner.to_owned(), prop.to_owned()),
                            ret,
                        );
                    } else if let Some(ty) =
                        ts_type_from_node(ann, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                    {
                        insert_unique(
                            &mut self.member_fields,
                            (owner.to_owned(), prop.to_owned()),
                            ty,
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

fn js_method_is_getter(member: Node<'_>) -> bool {
    let name_start = member
        .child_by_field_name("name")
        .map_or(member.end_byte(), |n| n.start_byte());
    let mut cur = member.walk();
    member
        .children(&mut cur)
        .any(|c| c.start_byte() < name_start && c.kind() == "get")
}

fn js_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression" | "non_null_expression" | "await_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn js_ts_receiver_type(name_node: Node<'_>, ctx: JsCtx<'_>) -> Option<String> {
    let function = name_node
        .parent()
        .filter(|function| function.kind() == "member_expression")?;
    if function.child_by_field_name("property") != Some(name_node) {
        return None;
    }
    let mut callee = function;
    let mut parent = callee.parent()?;
    while matches!(
        parent.kind(),
        "parenthesized_expression" | "non_null_expression"
    ) {
        callee = parent;
        parent = callee.parent()?;
    }
    let call = (parent.kind() == "call_expression"
        && parent.child_by_field_name("function") == Some(callee))
    .then_some(parent)?;
    let object = function.child_by_field_name("object")?;
    js_expr_type(object, call, ctx, MAX_RECEIVER_DEPTH)?
        .as_named()
        .map(str::to_owned)
}

fn enclosing_js_class(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    loop {
        node = node.parent()?;
        match node.kind() {
            "class_declaration" | "abstract_class_declaration" | "class" => {
                let name = node.child_by_field_name("name")?;
                let raw = text(name, source);
                return (!raw.is_empty()).then(|| raw.to_owned());
            }
            "function_expression"
            | "function_declaration"
            | "generator_function"
            | "generator_function_declaration" => return None,
            _ => {}
        }
    }
}

fn js_new_expr_type(node: Node<'_>, source: &str) -> Option<TsType> {
    if node.kind() != "new_expression" {
        return None;
    }
    let mut ctor = node.child_by_field_name("constructor")?;
    if ctor.kind() == "parenthesized_expression" {
        ctor = ctor.named_child(0)?;
    }
    match ctor.kind() {
        "identifier" | "type_identifier" => {
            let name = text(ctor, source);
            if matches!(name, "Array" | "Set")
                && let Some(arg) = node
                    .child_by_field_name("type_arguments")
                    .and_then(|ta| ta.named_child(0))
                && let Some(elem) = ts_type_from_node(arg, source, None, MAX_TYPE_UNWRAP_DEPTH)
                    .and_then(|t| t.as_named().map(str::to_owned))
            {
                return Some(TsType::Collection(elem));
            }
            (!name.is_empty()).then(|| TsType::Named(name.to_owned()))
        }
        "member_expression" => {
            let obj = ctor.child_by_field_name("object")?;
            let prop = ctor.child_by_field_name("property")?;
            if obj.kind() == "identifier" {
                Some(TsType::Named(format!(
                    "{}.{}",
                    text(obj, source),
                    text(prop, source)
                )))
            } else {
                Some(TsType::Named(text(prop, source).to_owned()))
            }
        }
        _ => None,
    }
}

/// Non-recursive inference for field/constructor initializers that do not need
/// scope lookup: `new Foo()`, `x as Foo`, `<Foo>x`, `x satisfies Foo`.
fn js_simple_value_type(value: Node<'_>, source: &str, self_class: Option<&str>) -> Option<TsType> {
    let value = js_unwrap_transparent(value);
    match value.kind() {
        "new_expression" => js_new_expr_type(value, source),
        "as_expression" | "satisfies_expression" => {
            let ty = value.named_child(1)?;
            ts_type_from_node(ty, source, self_class, MAX_TYPE_UNWRAP_DEPTH)
        }
        "type_assertion" => {
            let ta = value
                .named_child(0)
                .filter(|n| n.kind() == "type_arguments")?;
            let ty = ta.named_child(0)?;
            ts_type_from_node(ty, source, self_class, MAX_TYPE_UNWRAP_DEPTH)
        }
        _ => None,
    }
}

fn js_expr_type(expr: Node<'_>, context: Node<'_>, ctx: JsCtx<'_>, depth: u8) -> Option<TsType> {
    let expr = js_unwrap_transparent(expr);
    match expr.kind() {
        "this" => enclosing_js_class(context, ctx.source).map(TsType::Named),
        "new_expression" => js_new_expr_type(expr, ctx.source),
        "as_expression" | "satisfies_expression" => {
            let ty = expr.named_child(1)?;
            let self_cls = enclosing_js_class(context, ctx.source);
            ts_type_from_node(ty, ctx.source, self_cls.as_deref(), MAX_TYPE_UNWRAP_DEPTH)
        }
        "type_assertion" => {
            let ta = expr
                .named_child(0)
                .filter(|n| n.kind() == "type_arguments")?;
            let ty = ta.named_child(0)?;
            let self_cls = enclosing_js_class(context, ctx.source);
            ts_type_from_node(ty, ctx.source, self_cls.as_deref(), MAX_TYPE_UNWRAP_DEPTH)
        }
        "identifier" => {
            let name = text(expr, ctx.source);
            match js_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => (ctx.imported_qualifiers.contains(name)
                    || is_upper_ident(name))
                .then(|| TsType::Named(name.to_owned())),
            }
        }
        "member_expression" => {
            if depth == 0 {
                return None;
            }
            let inner = expr.child_by_field_name("object")?;
            let prop_name = text(expr.child_by_field_name("property")?, ctx.source);
            let inner_unwrapped = js_unwrap_transparent(inner);
            if inner_unwrapped.kind() == "this" {
                return ts_property_type(context, prop_name, ctx, depth - 1);
            }
            if inner_unwrapped.kind() == "identifier" {
                let ns = text(inner_unwrapped, ctx.source);
                if ctx.imported_qualifiers.contains(ns)
                    && is_upper_ident(prop_name)
                    && matches!(
                        js_binding_type(context, ns, ctx, depth - 1),
                        BindingLookup::NotBound
                    )
                {
                    return Some(TsType::Named(format!("{ns}.{prop_name}")));
                }
            }
            let owner_ty = js_expr_type(inner, context, ctx, depth - 1)?;
            let owner = owner_ty.as_named()?;
            let short_owner = owner.rsplit('.').next().unwrap_or(owner);
            ctx.env
                .member_fields
                .get(&(short_owner.to_owned(), prop_name.to_owned()))
                .and_then(|o| o.clone())
                .or_else(|| {
                    (short_owner == "PrismaClient" && !prop_name.starts_with('$'))
                        .then(|| TsType::Named(format!("PrismaClient.{prop_name}")))
                })
        }
        "subscript_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            let obj_ty = js_expr_type(obj, context, ctx, depth - 1)?;
            obj_ty
                .element_type()
                .map(|elem| TsType::Named(elem.to_owned()))
        }
        "call_expression" => {
            if depth == 0 {
                return None;
            }
            let func = js_unwrap_transparent(expr.child_by_field_name("function")?);
            match func.kind() {
                "identifier" => {
                    let fn_name = text(func, ctx.source);
                    if let Some(local_ret) = js_local_fn_return_type(context, fn_name, ctx.source) {
                        return local_ret;
                    }
                    if js_is_locally_bound(context, fn_name, ctx.source) {
                        return None;
                    }
                    ctx.env.fn_returns.get(fn_name).and_then(|o| o.clone())
                }
                "member_expression" => {
                    let recv = func.child_by_field_name("object")?;
                    let method_name = text(func.child_by_field_name("property")?, ctx.source);
                    let recv_ty = js_expr_type(recv, context, ctx, depth - 1)?;
                    match recv_ty {
                        TsType::Collection(elem) => match method_name {
                            "filter" | "slice" | "concat" | "sort" | "reverse" | "toSorted"
                            | "toReversed" | "values" => Some(TsType::Collection(elem)),
                            "find" | "findLast" | "at" | "pop" | "shift" => {
                                Some(TsType::Named(elem))
                            }
                            _ => None,
                        },
                        TsType::Named(owner) => {
                            let short_owner = owner.rsplit('.').next().unwrap_or(&owner);
                            ctx.env
                                .member_returns
                                .get(&(short_owner.to_owned(), method_name.to_owned()))
                                .and_then(|o| o.clone())
                        }
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Checks enclosing `statement_block`s (before `program`) for a locally
/// declared function or const-arrow with name `name`. Returns `Some(ret_ty)`
/// if found (shadowing any top-level function of the same name).
fn js_local_fn_return_type(from: Node<'_>, name: &str, source: &str) -> Option<Option<TsType>> {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if scope.kind() == "program" {
            break;
        }
        if scope.kind() == "statement_block" {
            let mut cursor = scope.walk();
            for stmt in scope.named_children(&mut cursor) {
                if stmt.start_byte() >= child.start_byte() {
                    break;
                }
                match stmt.kind() {
                    "function_declaration" | "generator_function_declaration"
                        if stmt
                            .child_by_field_name("name")
                            .is_some_and(|n| text(n, source) == name) =>
                    {
                        let ret = stmt.child_by_field_name("return_type").and_then(|r| {
                            ts_type_from_node(r, source, None, MAX_TYPE_UNWRAP_DEPTH)
                        });
                        return Some(ret);
                    }
                    "lexical_declaration" | "variable_declaration" => {
                        let mut vcur = stmt.walk();
                        for decl in stmt.named_children(&mut vcur) {
                            if decl.kind() == "variable_declarator"
                                && decl.child_by_field_name("name").is_some_and(|n| {
                                    n.kind() == "identifier" && text(n, source) == name
                                })
                            {
                                let ret = decl
                                    .child_by_field_name("value")
                                    .filter(|v| {
                                        matches!(v.kind(), "arrow_function" | "function_expression")
                                    })
                                    .and_then(|v| v.child_by_field_name("return_type"))
                                    .and_then(|r| {
                                        ts_type_from_node(r, source, None, MAX_TYPE_UNWRAP_DEPTH)
                                    })
                                    .or_else(|| {
                                        decl.child_by_field_name("type").and_then(|ann| {
                                            ts_function_type_return(ann, source, None)
                                        })
                                    });
                                return Some(ret);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        child = scope;
    }
    None
}

/// Checks whether `name` is shadowed by a local declaration or parameter inside
/// any enclosing scope strictly inside `program`.
fn js_is_locally_bound(from: Node<'_>, name: &str, source: &str) -> bool {
    let named = |node: Option<Node<'_>>| {
        node.is_some_and(|node| node.kind() == "identifier" && text(node, source) == name)
    };
    let mut child = from;
    while let Some(scope) = child.parent() {
        if scope.kind() == "program" {
            break;
        }
        match scope.kind() {
            "statement_block" => {
                let mut cursor = scope.walk();
                for statement in scope.named_children(&mut cursor) {
                    if statement.start_byte() >= child.start_byte() {
                        break;
                    }
                    if matches!(
                        statement.kind(),
                        "lexical_declaration" | "variable_declaration"
                    ) {
                        let mut inner = statement.walk();
                        for declarator in statement.named_children(&mut inner) {
                            if declarator.kind() == "variable_declarator"
                                && named(declarator.child_by_field_name("name"))
                            {
                                return true;
                            }
                        }
                    }
                }
            }
            "for_in_statement"
                if named(scope.child_by_field_name("left"))
                    && scope.child_by_field_name("right") != Some(child) =>
            {
                return true;
            }
            "catch_clause" if named(scope.child_by_field_name("parameter")) => return true,
            "arrow_function"
                if named(scope.child_by_field_name("parameter"))
                    && scope.child_by_field_name("parameter") != Some(child) =>
            {
                return true;
            }
            _ => {}
        }
        if let Some(parameters) = scope
            .child_by_field_name("parameters")
            .filter(|p| p.kind() == "formal_parameters")
            && parameters != child
        {
            let mut cursor = parameters.walk();
            for parameter in parameters.named_children(&mut cursor) {
                let matches_param = match parameter.kind() {
                    "required_parameter" | "optional_parameter" => {
                        named(parameter.child_by_field_name("pattern"))
                    }
                    "identifier" => text(parameter, source) == name,
                    "assignment_pattern" => named(parameter.child_by_field_name("left")),
                    _ => false,
                };
                if matches_param {
                    return true;
                }
            }
        }
        child = scope;
    }
    false
}

/// Infers the element type of the first parameter of a callback passed to a
/// collection method such as `orders.map(o => ...)` / `.filter` / `.forEach` / `.find`.
fn js_callback_element_type(func_node: Node<'_>, ctx: JsCtx<'_>, depth: u8) -> Option<TsType> {
    if depth == 0 {
        return None;
    }
    let mut arg = func_node;
    while let Some(parent) = arg
        .parent()
        .filter(|p| p.kind() == "parenthesized_expression")
    {
        arg = parent;
    }
    let args = arg.parent().filter(|p| p.kind() == "arguments")?;
    if args.named_child(0) != Some(arg) {
        return None;
    }
    let call = args.parent().filter(|p| {
        p.kind() == "call_expression" && p.child_by_field_name("arguments") == Some(args)
    })?;
    let callee = js_unwrap_transparent(call.child_by_field_name("function")?);
    if callee.kind() != "member_expression" {
        return None;
    }
    let method = text(callee.child_by_field_name("property")?, ctx.source);
    if !matches!(
        method,
        "map"
            | "filter"
            | "forEach"
            | "find"
            | "findIndex"
            | "findLast"
            | "findLastIndex"
            | "some"
            | "every"
            | "flatMap"
    ) {
        return None;
    }
    let receiver = callee.child_by_field_name("object")?;
    let recv_ty = js_expr_type(receiver, call, ctx, depth - 1)?;
    recv_ty
        .element_type()
        .map(|elem| TsType::Named(elem.to_owned()))
}

/// The type a JS/TS variable is declared or constructed with where `from` uses
/// it, looking through enclosing blocks and functions from the inside out.
fn js_binding_type(from: Node<'_>, name: &str, ctx: JsCtx<'_>, depth: u8) -> BindingLookup<TsType> {
    let source = ctx.source;
    let named = |node: Option<Node<'_>>| {
        node.is_some_and(|node| node.kind() == "identifier" && text(node, source) == name)
    };
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "statement_block" | "program" => {
                let mut cursor = scope.walk();
                let mut matched: Option<BindingLookup<TsType>> = None;
                for statement in scope.named_children(&mut cursor) {
                    if statement.start_byte() >= child.start_byte() {
                        break;
                    }
                    let decl_stmt = if statement.kind() == "export_statement" {
                        statement.child_by_field_name("declaration")
                    } else {
                        Some(statement)
                    };
                    let Some(stmt) = decl_stmt else { continue };
                    if !matches!(stmt.kind(), "lexical_declaration" | "variable_declaration") {
                        continue;
                    }
                    let mut inner = stmt.walk();
                    for declarator in stmt.named_children(&mut inner) {
                        if declarator.kind() == "variable_declarator"
                            && named(declarator.child_by_field_name("name"))
                        {
                            let self_cls = enclosing_js_class(declarator, source);
                            let ty = declarator
                                .child_by_field_name("type")
                                .and_then(|ann| {
                                    ts_type_from_node(
                                        ann,
                                        source,
                                        self_cls.as_deref(),
                                        MAX_TYPE_UNWRAP_DEPTH,
                                    )
                                })
                                .or_else(|| {
                                    let val = declarator.child_by_field_name("value")?;
                                    if depth > 0 {
                                        js_expr_type(val, declarator, ctx, depth - 1)
                                    } else {
                                        js_simple_value_type(val, source, self_cls.as_deref())
                                    }
                                });
                            matched = Some(match ty {
                                Some(ty) => BindingLookup::Typed(ty),
                                None => BindingLookup::UntypedLocal,
                            });
                        }
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "for_in_statement" if named(scope.child_by_field_name("left")) => {
                if scope.child_by_field_name("right") == Some(child) {
                    child = scope;
                    continue;
                }
                if depth > 0
                    && scope
                        .child_by_field_name("operator")
                        .is_some_and(|op| text(op, source) == "of")
                    && let Some(right) = scope.child_by_field_name("right")
                    && let Some(elem) = js_expr_type(right, scope, ctx, depth - 1)
                        .and_then(|ty| ty.element_type().map(|e| TsType::Named(e.to_owned())))
                {
                    return BindingLookup::Typed(elem);
                }
                return BindingLookup::UntypedLocal;
            }
            "catch_clause" if named(scope.child_by_field_name("parameter")) => {
                return BindingLookup::UntypedLocal;
            }
            "arrow_function" if named(scope.child_by_field_name("parameter")) => {
                if scope.child_by_field_name("parameter") == Some(child) {
                    child = scope;
                    continue;
                }
                return match js_callback_element_type(scope, ctx, depth) {
                    Some(ty) => BindingLookup::Typed(ty),
                    None => BindingLookup::UntypedLocal,
                };
            }
            _ => {}
        }
        if let Some(parameters) = scope
            .child_by_field_name("parameters")
            .filter(|parameters| parameters.kind() == "formal_parameters")
            && parameters != child
        {
            let is_callback = matches!(scope.kind(), "arrow_function" | "function_expression");
            let mut cursor = parameters.walk();
            for (param_idx, parameter) in parameters.named_children(&mut cursor).enumerate() {
                match parameter.kind() {
                    "required_parameter" | "optional_parameter"
                        if named(parameter.child_by_field_name("pattern")) =>
                    {
                        let self_cls = enclosing_js_class(parameter, source);
                        let ty = parameter
                            .child_by_field_name("type")
                            .and_then(|ann| {
                                ts_type_from_node(
                                    ann,
                                    source,
                                    self_cls.as_deref(),
                                    MAX_TYPE_UNWRAP_DEPTH,
                                )
                            })
                            .or_else(|| {
                                (is_callback && param_idx == 0)
                                    .then(|| js_callback_element_type(scope, ctx, depth))
                                    .flatten()
                            })
                            .or_else(|| {
                                let val = parameter.child_by_field_name("value")?;
                                if depth > 0 {
                                    js_expr_type(val, parameter, ctx, depth - 1)
                                } else {
                                    js_simple_value_type(val, source, self_cls.as_deref())
                                }
                            });
                        return match ty {
                            Some(ty) => BindingLookup::Typed(ty),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                    "identifier" if text(parameter, source) == name => {
                        let ty = (is_callback && param_idx == 0)
                            .then(|| js_callback_element_type(scope, ctx, depth))
                            .flatten();
                        return match ty {
                            Some(ty) => BindingLookup::Typed(ty),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                    "assignment_pattern" if named(parameter.child_by_field_name("left")) => {
                        let self_cls = enclosing_js_class(parameter, source);
                        let ty = parameter
                            .child_by_field_name("right")
                            .and_then(|val| {
                                if depth > 0 {
                                    js_expr_type(val, parameter, ctx, depth - 1)
                                } else {
                                    js_simple_value_type(val, source, self_cls.as_deref())
                                }
                            })
                            .or_else(|| {
                                (is_callback && param_idx == 0)
                                    .then(|| js_callback_element_type(scope, ctx, depth))
                                    .flatten()
                            });
                        return match ty {
                            Some(ty) => BindingLookup::Typed(ty),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                    _ => {}
                }
            }
        }
        child = scope;
    }
    BindingLookup::NotBound
}

/// The type of property `name` of the class whose method `from` is in: a
/// field (`port: Port` or `repo = new Repo()`), a getter (`get repo(): Repo`),
/// a constructor parameter property (`constructor(private port: Port)`), or a
/// constructor assignment (`this.repo = new Repo()` or `this.repo = repo` with
/// typed param `repo: Repo`).
fn ts_property_type(from: Node<'_>, name: &str, ctx: JsCtx<'_>, depth: u8) -> Option<TsType> {
    let source = ctx.source;
    let mut node = from;
    let body = loop {
        node = node.parent()?;
        match node.kind() {
            "class_body" => break node,
            "function_expression"
            | "function_declaration"
            | "generator_function"
            | "generator_function_declaration" => return None,
            _ => {}
        }
    };
    let self_cls = body
        .parent()
        .and_then(|c| c.child_by_field_name("name"))
        .map(|n| text(n, source));
    let named = |node: Option<Node<'_>>| node.is_some_and(|node| text(node, source) == name);
    let mut cursor = body.walk();
    for member in body.named_children(&mut cursor) {
        match member.kind() {
            "public_field_definition" | "field_definition"
                if named(
                    member
                        .child_by_field_name("name")
                        .or_else(|| member.child_by_field_name("property")),
                ) =>
            {
                return member
                    .child_by_field_name("type")
                    .and_then(|ann| ts_type_from_node(ann, source, self_cls, MAX_TYPE_UNWRAP_DEPTH))
                    .or_else(|| {
                        let val = member.child_by_field_name("value")?;
                        if depth > 0 {
                            js_expr_type(val, member, ctx, depth - 1)
                        } else {
                            js_simple_value_type(val, source, self_cls)
                        }
                    });
            }
            "method_definition"
                if js_method_is_getter(member) && named(member.child_by_field_name("name")) =>
            {
                if let Some(ret) = member
                    .child_by_field_name("return_type")
                    .and_then(|r| ts_type_from_node(r, source, self_cls, MAX_TYPE_UNWRAP_DEPTH))
                {
                    return Some(ret);
                }
            }
            "method_definition"
                if member
                    .child_by_field_name("name")
                    .is_some_and(|method| text(method, source) == "constructor") =>
            {
                let mut ctor_param_types: HashMap<&str, TsType> = HashMap::new();
                if let Some(parameters) = member.child_by_field_name("parameters") {
                    let mut inner = parameters.walk();
                    for parameter in parameters.named_children(&mut inner) {
                        let pat = parameter.child_by_field_name("pattern");
                        let ty = parameter.child_by_field_name("type").and_then(|ann| {
                            ts_type_from_node(ann, source, self_cls, MAX_TYPE_UNWRAP_DEPTH)
                        });
                        if let (Some(pat), Some(ty_val)) = (pat, &ty)
                            && pat.kind() == "identifier"
                        {
                            ctor_param_types.insert(text(pat, source), ty_val.clone());
                        }
                        let property = {
                            let mut marks = parameter.walk();
                            parameter.children(&mut marks).any(|mark| {
                                matches!(mark.kind(), "accessibility_modifier" | "readonly")
                            })
                        };
                        if property && named(pat) {
                            return ty;
                        }
                    }
                }
                if let Some(ctor_body) = member.child_by_field_name("body") {
                    let mut found = None;
                    walk(ctor_body, |stmt| {
                        if found.is_some() || stmt.kind() != "assignment_expression" {
                            return;
                        }
                        let Some(left) = stmt.child_by_field_name("left") else {
                            return;
                        };
                        let Some(right) = stmt.child_by_field_name("right") else {
                            return;
                        };
                        if left.kind() == "member_expression"
                            && left
                                .child_by_field_name("object")
                                .is_some_and(|o| o.kind() == "this")
                            && named(left.child_by_field_name("property"))
                        {
                            found = if depth > 0 {
                                js_expr_type(right, stmt, ctx, depth - 1)
                            } else {
                                js_simple_value_type(right, source, self_cls)
                            }
                            .or_else(|| {
                                (right.kind() == "identifier")
                                    .then(|| ctor_param_types.get(text(right, source)).cloned())
                                    .flatten()
                            });
                        }
                    });
                    if found.is_some() {
                        return found;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn ts_type_ident_leaf<'a>(mut ty: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        match ty.kind() {
            "nested_type_identifier" => ty = ty.child_by_field_name("name")?,
            "type_identifier" | "identifier" => {
                let name = text(ty, source);
                return (!name.is_empty()).then_some(name);
            }
            _ => return None,
        }
    }
    None
}

fn ts_function_type_return(
    mut node: Node<'_>,
    source: &str,
    self_class: Option<&str>,
) -> Option<TsType> {
    for _ in 0..6 {
        match node.kind() {
            "type_annotation" | "parenthesized_type" => node = node.named_child(0)?,
            "function_type" => {
                return node
                    .child_by_field_name("return_type")
                    .and_then(|r| ts_type_from_node(r, source, self_class, MAX_TYPE_UNWRAP_DEPTH));
            }
            _ => return None,
        }
    }
    None
}

fn ts_collect_union_branches<'a>(node: Node<'a>, out: &mut Vec<Node<'a>>, budget: u8) {
    if budget == 0 {
        out.push(node);
        return;
    }
    let mut inner = node;
    while inner.kind() == "parenthesized_type" {
        let Some(next) = inner.named_child(0) else {
            break;
        };
        inner = next;
    }
    if inner.kind() == "union_type" {
        let mut cursor = inner.walk();
        for branch in inner.named_children(&mut cursor) {
            ts_collect_union_branches(branch, out, budget - 1);
        }
    } else {
        out.push(inner);
    }
}

fn ts_is_nullish_type(mut node: Node<'_>, source: &str) -> bool {
    for _ in 0..6 {
        match node.kind() {
            "parenthesized_type" | "literal_type" => {
                let Some(next) = node.named_child(0) else {
                    return false;
                };
                node = next;
            }
            "null" | "undefined" => return true,
            "predefined_type" => {
                return matches!(text(node, source), "null" | "undefined" | "void");
            }
            _ => return false,
        }
    }
    false
}

/// Extracts a named or collection type from a TypeScript type annotation,
/// unwrapping `Promise<T>`, `Readonly<T>`, `Partial<T>`, `Required<T>`,
/// `NonNullable<T>`, `Awaited<T>`, `T | null`, `T | undefined`, and array /
/// `Array<T>` / `ReadonlyArray<T>` / `Set<T>` collection types.
fn ts_type_from_node(
    node: Node<'_>,
    source: &str,
    self_class: Option<&str>,
    depth: u8,
) -> Option<TsType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "type_annotation" | "parenthesized_type" | "readonly_type" => {
            ts_type_from_node(node.named_child(0)?, source, self_class, depth - 1)
        }
        "this_type" => self_class.map(|c| TsType::Named(c.to_owned())),
        "union_type" => {
            let mut branches = Vec::new();
            ts_collect_union_branches(node, &mut branches, 8);
            let mut non_nullish = branches
                .into_iter()
                .filter(|b| !ts_is_nullish_type(*b, source));
            let only = non_nullish.next()?;
            if non_nullish.next().is_some() {
                return None;
            }
            ts_type_from_node(only, source, self_class, depth - 1)
        }
        "array_type" => {
            let elem = node.named_child(0)?;
            ts_type_from_node(elem, source, self_class, depth - 1)?
                .as_named()
                .map(|n| TsType::Collection(n.to_owned()))
        }
        "generic_type" => {
            let name_node = node.child_by_field_name("name")?;
            let raw_name = ts_type_ident_leaf(name_node, source)?;
            let first_arg = node
                .child_by_field_name("type_arguments")
                .and_then(|ta| ta.named_child(0));
            match raw_name {
                "Promise" | "PromiseLike" | "Awaited" | "Readonly" | "Partial" | "Required"
                | "NonNullable" => ts_type_from_node(first_arg?, source, self_class, depth - 1),
                "Array"
                | "ReadonlyArray"
                | "Set"
                | "ReadonlySet"
                | "Iterable"
                | "IterableIterator"
                | "AsyncIterable"
                | "AsyncIterableIterator" => {
                    ts_type_from_node(first_arg?, source, self_class, depth - 1)?
                        .as_named()
                        .map(|n| TsType::Collection(n.to_owned()))
                }
                _ => Some(TsType::Named(raw_name.to_owned())),
            }
        }
        "nested_type_identifier" => {
            ts_type_ident_leaf(node, source).map(|n| TsType::Named(n.to_owned()))
        }
        "type_identifier" => {
            let name = text(node, source);
            (!name.is_empty() && name != "const").then(|| TsType::Named(name.to_owned()))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Python receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum PyType {
    /// A single named class/type (`OrderService`, `pkg.OrderService`).
    Named(String),
    /// A non-context-manager collection (`list[Order]`, `Sequence[Order]`, `set[Order]`, `tuple[Order, ...]`).
    Collection(String),
    /// An iterator/generator (`Iterator[OrderRepo]`, `Generator[OrderRepo, ...]`),
    /// valid in both `for` loops and `@contextmanager` `with` blocks.
    Yielding(String),
    /// A context manager (`ContextManager[OrderRepo]`, `AsyncContextManager[OrderRepo]`).
    ContextManager(String),
    /// A mapping (`dict[K, V]`, `Mapping[K, V]`).
    Mapping {
        key: Option<String>,
        value: Option<String>,
    },
}

impl PyType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            _ => None,
        }
    }

    fn for_item_type(&self) -> Option<Self> {
        match self {
            Self::Collection(elem) | Self::Yielding(elem) => Some(Self::Named(elem.clone())),
            Self::Mapping { key: Some(k), .. } => Some(Self::Named(k.clone())),
            _ => None,
        }
    }

    fn with_target_type(&self) -> Option<Self> {
        match self {
            Self::Named(ty) | Self::ContextManager(ty) | Self::Yielding(ty) => {
                Some(Self::Named(ty.clone()))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct PyFileEnv {
    fn_returns: HashMap<String, Option<PyType>>,
    method_returns: HashMap<(String, String), Option<PyType>>,
    class_fields: HashMap<(String, String), Option<PyType>>,
}

#[derive(Clone, Copy)]
struct PyCtx<'a> {
    source: &'a str,
    imported_qualifiers: &'a HashSet<String>,
    env: &'a PyFileEnv,
}

impl PyFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        // Pass 1: top-level function return types (including decorated defs).
        let mut cursor = root.walk();
        for stmt in root.named_children(&mut cursor) {
            let func = match stmt.kind() {
                "function_definition" => stmt,
                "decorated_definition" => match stmt.child_by_field_name("definition") {
                    Some(def) if def.kind() == "function_definition" => def,
                    _ => continue,
                },
                _ => continue,
            };
            if let Some(name) = func
                .child_by_field_name("name")
                .map(|n| text(n, source))
                .filter(|n| !n.is_empty())
                && let Some(ret) = func
                    .child_by_field_name("return_type")
                    .and_then(|r| py_type_from_node(r, source, None, MAX_TYPE_UNWRAP_DEPTH))
            {
                insert_unique(&mut env.fn_returns, name.to_owned(), ret);
            }
        }

        // Pass 2: classes, methods, @property descriptors, class attributes, and __init__ self fields.
        walk(root, |node| {
            if node.kind() != "class_definition" {
                return;
            }
            let Some(owner) = node
                .child_by_field_name("name")
                .map(|n| text(n, source))
                .filter(|n| !n.is_empty())
            else {
                return;
            };
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            env.collect_class_members(owner, body, source);
        });

        env
    }

    fn collect_class_members(&mut self, owner: &str, body: Node<'_>, source: &str) {
        let mut cursor = body.walk();
        for item in body.named_children(&mut cursor) {
            let (is_property, actual) = if item.kind() == "decorated_definition" {
                let mut dcur = item.walk();
                let is_prop = item
                    .named_children(&mut dcur)
                    .filter(|c| c.kind() == "decorator")
                    .any(|dec| {
                        dec.named_child(0).is_some_and(|expr| {
                            let raw = text(expr, source).trim();
                            raw == "property" || raw.ends_with(".property")
                        })
                    });
                (
                    is_prop,
                    item.child_by_field_name("definition").unwrap_or(item),
                )
            } else {
                (false, item)
            };

            if actual.kind() == "expression_statement"
                && let Some(assign) = actual.named_child(0).filter(|n| n.kind() == "assignment")
                && let Some(left) = assign
                    .child_by_field_name("left")
                    .filter(|l| l.kind() == "identifier")
            {
                let field = text(left, source);
                let ty = assign
                    .child_by_field_name("type")
                    .and_then(|t| py_type_from_node(t, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH))
                    .or_else(|| {
                        assign
                            .child_by_field_name("right")
                            .and_then(|r| py_simple_rhs_type(r, source, &self.fn_returns))
                    });
                if let Some(ty) = ty {
                    insert_unique(
                        &mut self.class_fields,
                        (owner.to_owned(), field.to_owned()),
                        ty,
                    );
                }
                continue;
            }

            if actual.kind() != "function_definition" {
                continue;
            }
            let Some(mname) = actual
                .child_by_field_name("name")
                .map(|n| text(n, source))
                .filter(|n| !n.is_empty())
            else {
                continue;
            };
            if let Some(ret) = actual
                .child_by_field_name("return_type")
                .and_then(|r| py_type_from_node(r, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH))
            {
                if is_property {
                    insert_unique(
                        &mut self.class_fields,
                        (owner.to_owned(), mname.to_owned()),
                        ret,
                    );
                } else {
                    insert_unique(
                        &mut self.method_returns,
                        (owner.to_owned(), mname.to_owned()),
                        ret,
                    );
                }
            }
            if mname == "__init__" {
                let param_types = py_init_param_types(actual, source, Some(owner));
                if let Some(init_body) = actual.child_by_field_name("body") {
                    walk(init_body, |n| {
                        if n.kind() != "assignment" {
                            return;
                        }
                        let Some(left) = n.child_by_field_name("left") else {
                            return;
                        };
                        if left.kind() == "attribute"
                            && left.child_by_field_name("object").is_some_and(|o| {
                                o.kind() == "identifier" && text(o, source) == "self"
                            })
                            && let Some(field) = left
                                .child_by_field_name("attribute")
                                .map(|a| text(a, source))
                                .filter(|a| !a.is_empty())
                        {
                            let ty = n
                                .child_by_field_name("type")
                                .and_then(|t| {
                                    py_type_from_node(t, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                                })
                                .or_else(|| {
                                    let right = n.child_by_field_name("right")?;
                                    py_simple_rhs_type(right, source, &self.fn_returns).or_else(
                                        || {
                                            (right.kind() == "identifier")
                                                .then(|| {
                                                    param_types.get(text(right, source)).cloned()
                                                })
                                                .flatten()
                                        },
                                    )
                                });
                            if let Some(ty) = ty {
                                insert_unique(
                                    &mut self.class_fields,
                                    (owner.to_owned(), field.to_owned()),
                                    ty,
                                );
                            }
                        }
                    });
                }
            }
        }
    }
}

fn py_init_param_types<'a>(
    func: Node<'_>,
    source: &'a str,
    self_class: Option<&str>,
) -> HashMap<&'a str, PyType> {
    let mut param_types = HashMap::new();
    let Some(params) = func.child_by_field_name("parameters") else {
        return param_types;
    };
    let mut pcur = params.walk();
    for param in params.named_children(&mut pcur) {
        let (pname, pty) = match param.kind() {
            "typed_parameter" => {
                let mut ic = param.walk();
                let id = param
                    .named_children(&mut ic)
                    .find(|c| c.kind() == "identifier");
                (
                    id.map(|i| text(i, source)),
                    param.child_by_field_name("type").and_then(|t| {
                        py_type_from_node(t, source, self_class, MAX_TYPE_UNWRAP_DEPTH)
                    }),
                )
            }
            "typed_default_parameter" => (
                param.child_by_field_name("name").map(|n| text(n, source)),
                param
                    .child_by_field_name("type")
                    .and_then(|t| py_type_from_node(t, source, self_class, MAX_TYPE_UNWRAP_DEPTH)),
            ),
            _ => (None, None),
        };
        if let (Some(n), Some(t)) = (pname, pty) {
            param_types.insert(n, t);
        }
    }
    param_types
}

fn py_simple_rhs_type(
    rhs: Node<'_>,
    source: &str,
    fn_returns: &HashMap<String, Option<PyType>>,
) -> Option<PyType> {
    let rhs = py_unwrap_transparent(rhs);
    if rhs.kind() != "call" {
        return None;
    }
    if let Some(ctor) = py_ctor_call_type(rhs, source) {
        return Some(PyType::Named(ctor));
    }
    let func = rhs.child_by_field_name("function")?;
    if func.kind() == "identifier" {
        return fn_returns.get(text(func, source)).and_then(|o| o.clone());
    }
    None
}

fn py_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression" | "await" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn py_receiver_type(name_node: Node<'_>, ctx: PyCtx<'_>) -> Option<String> {
    let attr = name_node
        .parent()
        .filter(|attr| attr.kind() == "attribute")?;
    let call = attr.parent().filter(|call| {
        call.kind() == "call" && call.child_by_field_name("function") == Some(attr)
    })?;
    if attr.child_by_field_name("attribute") != Some(name_node) {
        return None;
    }
    let object = attr.child_by_field_name("object")?;
    py_expr_type(object, call, ctx, MAX_RECEIVER_DEPTH)?
        .as_named()
        .map(str::to_owned)
}

fn py_expr_type(expr: Node<'_>, context: Node<'_>, ctx: PyCtx<'_>, depth: u8) -> Option<PyType> {
    let expr = py_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "identifier" => {
            let obj_name = text(expr, source);
            if matches!(obj_name, "self" | "cls") {
                return enclosing_py_class(context, source).map(PyType::Named);
            }
            match py_binding_type(context, obj_name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => (ctx.imported_qualifiers.contains(obj_name)
                    || is_upper_ident(obj_name))
                .then(|| PyType::Named(obj_name.to_owned())),
            }
        }
        "attribute" => {
            if depth == 0 {
                return None;
            }
            let inner = expr.child_by_field_name("object")?;
            let field = text(expr.child_by_field_name("attribute")?, source);
            let inner_unwrapped = py_unwrap_transparent(inner);
            if inner_unwrapped.kind() == "identifier"
                && matches!(text(inner_unwrapped, source), "self" | "cls")
            {
                return py_self_field_type(context, field, ctx, depth - 1);
            }
            if let Some(chain) = py_dotted_ident_chain(expr, source) {
                let root_ident = chain.split('.').next().unwrap_or(&chain);
                if matches!(
                    py_binding_type(context, root_ident, ctx, 0),
                    BindingLookup::NotBound
                ) {
                    if ctx.imported_qualifiers.contains(&chain) {
                        return Some(PyType::Named(chain));
                    }
                    if let Some((prefix, last)) = chain.rsplit_once('.')
                        && ctx.imported_qualifiers.contains(prefix)
                        && is_upper_ident(last)
                    {
                        return Some(PyType::Named(chain));
                    }
                }
            }
            let owner_ty = py_expr_type(inner, context, ctx, depth - 1)?;
            let owner = owner_ty.as_named()?;
            let short_owner = owner.rsplit('.').next().unwrap_or(owner);
            ctx.env
                .class_fields
                .get(&(short_owner.to_owned(), field.to_owned()))
                .and_then(|o| o.clone())
        }
        "subscript" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("value")?;
            match py_expr_type(obj, context, ctx, depth - 1)? {
                PyType::Collection(elem) | PyType::Yielding(elem) => Some(PyType::Named(elem)),
                PyType::Mapping { value: Some(v), .. } => Some(PyType::Named(v)),
                _ => None,
            }
        }
        "call" => {
            if depth == 0 {
                return None;
            }
            let func = py_unwrap_transparent(expr.child_by_field_name("function")?);
            if func.kind() == "identifier" {
                let fname = text(func, source);
                if fname == "super" {
                    return py_super_base_type(context, expr, source).map(PyType::Named);
                }
                if fname == "cls" {
                    return enclosing_py_class(context, source).map(PyType::Named);
                }
            }
            if let Some(ctor) = py_ctor_call_type(expr, source) {
                return Some(PyType::Named(ctor));
            }
            match func.kind() {
                "identifier" => {
                    let fname = text(func, source);
                    if let Some(nested_ret) = py_nested_def_return_type(context, fname, source) {
                        return nested_ret;
                    }
                    if py_is_locally_bound(context, fname, source) {
                        return None;
                    }
                    ctx.env.fn_returns.get(fname).and_then(|o| o.clone())
                }
                "attribute" => {
                    let recv = func.child_by_field_name("object")?;
                    let mname = text(func.child_by_field_name("attribute")?, source);
                    let recv_ty = py_expr_type(recv, context, ctx, depth - 1)?;
                    match recv_ty {
                        PyType::Mapping { key, value } => match mname {
                            "values" => value.map(PyType::Collection),
                            "keys" => key.map(PyType::Collection),
                            "get" | "pop" | "setdefault" => value.map(PyType::Named),
                            _ => None,
                        },
                        PyType::Named(owner) => {
                            let short_owner = owner.rsplit('.').next().unwrap_or(&owner);
                            ctx.env
                                .method_returns
                                .get(&(short_owner.to_owned(), mname.to_owned()))
                                .and_then(|o| o.clone())
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn py_dotted_ident_chain(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "identifier" => Some(text(node, source).to_owned()),
        "attribute" => {
            let left = py_dotted_ident_chain(node.child_by_field_name("object")?, source)?;
            let right = text(node.child_by_field_name("attribute")?, source);
            Some(format!("{left}.{right}"))
        }
        "member_type" => {
            let mut parts = Vec::new();
            let mut cur = node.walk();
            for child in node.named_children(&mut cur) {
                let inner = if child.kind() == "type" {
                    child.named_child(0)?
                } else {
                    child
                };
                parts.push(py_dotted_ident_chain(inner, source)?);
            }
            (!parts.is_empty()).then(|| parts.join("."))
        }
        _ => None,
    }
}

fn enclosing_py_class(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "class_definition" {
            return parent
                .child_by_field_name("name")
                .map(|n| text(n, source).to_owned());
        }
        node = parent;
    }
    None
}

/// Resolves `super()` (or `super(Child, self)`) to the single unambiguous base
/// class when `class Child(Base)` has a single clean identifier or dotted base.
/// Returns `None` for multiple inheritance, generics, or dynamic expressions.
fn py_super_base_type(from: Node<'_>, call: Node<'_>, source: &str) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut acur = args.walk();
    let arg_nodes: Vec<Node<'_>> = args.named_children(&mut acur).collect();

    let mut node = from;
    let class_node = loop {
        node = node.parent()?;
        if node.kind() == "class_definition" {
            break node;
        }
    };
    let class_name = class_node
        .child_by_field_name("name")
        .map(|n| text(n, source))?;

    match arg_nodes.as_slice() {
        [] => {}
        [first, _second] if first.kind() == "identifier" && text(*first, source) == class_name => {}
        _ => return None,
    }

    let supers = class_node.child_by_field_name("superclasses")?;
    let mut scur = supers.walk();
    let mut bases = Vec::new();
    for item in supers.named_children(&mut scur) {
        match item.kind() {
            "keyword_argument" => continue,
            "list_splat" | "dictionary_splat" => return None,
            _ => bases.push(item),
        }
    }
    if bases.len() != 1 {
        return None;
    }
    let base = bases[0];
    match base.kind() {
        "identifier" => {
            let name = text(base, source);
            (!name.is_empty() && name != "object").then(|| name.to_owned())
        }
        "attribute" => py_dotted_ident_chain(base, source),
        _ => None,
    }
}

fn py_unwrap_type_node(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..8 {
        match node.kind() {
            "type" | "parenthesized_expression" => {
                let Some(next) = node.named_child(0) else {
                    break;
                };
                node = next;
            }
            _ => break,
        }
    }
    node
}

fn py_is_none_type(node: Node<'_>, source: &str) -> bool {
    let inner = py_unwrap_type_node(node);
    inner.kind() == "none" || (inner.kind() == "identifier" && text(inner, source) == "None")
}

fn py_collect_union_branches<'a>(
    node: Node<'a>,
    source: &str,
    out: &mut Vec<Node<'a>>,
    budget: u8,
) -> bool {
    if budget == 0 {
        out.push(node);
        return true;
    }
    let inner = py_unwrap_type_node(node);
    match inner.kind() {
        "union_type" => {
            let mut cur = inner.walk();
            for branch in inner.named_children(&mut cur) {
                if !py_collect_union_branches(branch, source, out, budget - 1) {
                    return false;
                }
            }
            true
        }
        "binary_operator" => {
            let Some(op) = inner.child_by_field_name("operator") else {
                return false;
            };
            if text(op, source) != "|" {
                return false;
            }
            let (Some(left), Some(right)) = (
                inner.child_by_field_name("left"),
                inner.child_by_field_name("right"),
            ) else {
                return false;
            };
            py_collect_union_branches(left, source, out, budget - 1)
                && py_collect_union_branches(right, source, out, budget - 1)
        }
        _ => {
            out.push(inner);
            true
        }
    }
}

fn py_generic_parts<'a>(node: Node<'a>, source: &str) -> Option<(String, Vec<Node<'a>>)> {
    match node.kind() {
        "generic_type" => {
            let base = node.named_child(0)?;
            let base_name = py_dotted_ident_chain(py_unwrap_type_node(base), source)?;
            let params = node
                .named_child(1)
                .filter(|n| n.kind() == "type_parameter")?;
            let mut cur = params.walk();
            let args = params.named_children(&mut cur).collect();
            Some((base_name, args))
        }
        "subscript" => {
            let base = node
                .child_by_field_name("value")
                .or_else(|| node.named_child(0))?;
            let base_name = py_dotted_ident_chain(py_unwrap_type_node(base), source)?;
            let mut cur = node.walk();
            let mut raw_args: Vec<Node<'a>> =
                node.children_by_field_name("subscript", &mut cur).collect();
            if raw_args.is_empty() {
                let mut ncur = node.walk();
                raw_args = node.named_children(&mut ncur).skip(1).collect();
            }
            let args = if raw_args.len() == 1
                && matches!(raw_args[0].kind(), "tuple" | "expression_list")
            {
                let mut tcur = raw_args[0].walk();
                raw_args[0].named_children(&mut tcur).collect()
            } else {
                raw_args
            };
            Some((base_name, args))
        }
        _ => None,
    }
}

fn py_is_builtin_type_name(name: &str) -> bool {
    matches!(
        name,
        "int"
            | "str"
            | "float"
            | "bool"
            | "bytes"
            | "bytearray"
            | "complex"
            | "list"
            | "dict"
            | "set"
            | "frozenset"
            | "tuple"
            | "Any"
            | "object"
            | "None"
            | "Never"
            | "NoReturn"
            | "Callable"
            | "Optional"
            | "Union"
            | "List"
            | "Dict"
            | "Set"
            | "FrozenSet"
            | "Tuple"
            | "Sequence"
            | "MutableSequence"
            | "Mapping"
            | "MutableMapping"
            | "Iterable"
            | "Iterator"
            | "Generator"
            | "AsyncIterable"
            | "AsyncIterator"
            | "AsyncGenerator"
            | "ContextManager"
            | "AbstractContextManager"
            | "AsyncContextManager"
            | "AbstractAsyncContextManager"
            | "Literal"
            | "Protocol"
            | "Generic"
            | "Final"
            | "ClassVar"
            | "Annotated"
            | "TypeVar"
            | "ParamSpec"
            | "Concatenate"
            | "TypeGuard"
            | "TypeIs"
            | "Unpack"
    )
}

fn py_type_from_node(
    node: Node<'_>,
    source: &str,
    self_class: Option<&str>,
    depth: u8,
) -> Option<PyType> {
    if depth == 0 {
        return None;
    }
    let ty = py_unwrap_type_node(node);
    match ty.kind() {
        "union_type" | "binary_operator" => {
            let mut branches = Vec::new();
            if !py_collect_union_branches(ty, source, &mut branches, 8) {
                return None;
            }
            let mut non_none = branches
                .into_iter()
                .filter(|b| !py_is_none_type(*b, source));
            let only = non_none.next()?;
            if non_none.next().is_some() {
                return None;
            }
            py_type_from_node(only, source, self_class, depth - 1)
        }
        "generic_type" | "subscript" => {
            let (base_full, args) = py_generic_parts(ty, source)?;
            let base_short = base_full.rsplit('.').next().unwrap_or(&base_full);
            match base_short {
                "Optional" | "Annotated" | "Final" | "ClassVar" | "Awaitable" | "Required"
                | "NotRequired" | "ReadOnly" | "Type" | "type" => {
                    py_type_from_node(*args.first()?, source, self_class, depth - 1)
                }
                "Union" => {
                    let mut non_none = args.into_iter().filter(|a| !py_is_none_type(*a, source));
                    let only = non_none.next()?;
                    if non_none.next().is_some() {
                        return None;
                    }
                    py_type_from_node(only, source, self_class, depth - 1)
                }
                "Coroutine" => py_type_from_node(*args.get(2)?, source, self_class, depth - 1),
                "list" | "List" | "set" | "Set" | "frozenset" | "FrozenSet" | "Sequence"
                | "MutableSequence" | "Iterable" | "AsyncIterable" | "Collection"
                | "AbstractSet" | "MutableSet" | "Reversible" | "deque" | "Deque" => {
                    py_type_from_node(*args.first()?, source, self_class, depth - 1)?
                        .as_named()
                        .map(|n| PyType::Collection(n.to_owned()))
                }
                "Iterator" | "AsyncIterator" | "Generator" | "AsyncGenerator" => {
                    py_type_from_node(*args.first()?, source, self_class, depth - 1)?
                        .as_named()
                        .map(|n| PyType::Yielding(n.to_owned()))
                }
                "ContextManager"
                | "AbstractContextManager"
                | "AsyncContextManager"
                | "AbstractAsyncContextManager" => {
                    py_type_from_node(*args.first()?, source, self_class, depth - 1)?
                        .as_named()
                        .map(|n| PyType::ContextManager(n.to_owned()))
                }
                "tuple" | "Tuple" => {
                    if args.len() == 2 && text(py_unwrap_type_node(args[1]), source) == "..." {
                        py_type_from_node(args[0], source, self_class, depth - 1)?
                            .as_named()
                            .map(|n| PyType::Collection(n.to_owned()))
                    } else if args.len() == 1 {
                        py_type_from_node(args[0], source, self_class, depth - 1)?
                            .as_named()
                            .map(|n| PyType::Collection(n.to_owned()))
                    } else if args.len() >= 2 {
                        let first = py_type_from_node(args[0], source, self_class, depth - 1)?
                            .as_named()?
                            .to_owned();
                        if args[1..].iter().all(|a| {
                            py_type_from_node(*a, source, self_class, depth - 1)
                                .and_then(|t| t.as_named().map(str::to_owned))
                                .as_deref()
                                == Some(first.as_str())
                        }) {
                            Some(PyType::Collection(first))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
                "dict" | "Dict" | "Mapping" | "MutableMapping" | "DefaultDict" | "OrderedDict"
                | "ChainMap" => {
                    if args.len() != 2 {
                        return None;
                    }
                    let key = py_type_from_node(args[0], source, self_class, depth - 1)
                        .and_then(|t| t.as_named().map(str::to_owned));
                    let value = py_type_from_node(args[1], source, self_class, depth - 1)
                        .and_then(|t| t.as_named().map(str::to_owned));
                    (key.is_some() || value.is_some()).then_some(PyType::Mapping { key, value })
                }
                other => (!py_is_builtin_type_name(other)).then_some(PyType::Named(base_full)),
            }
        }
        "identifier" => {
            let name = text(ty, source);
            if name == "Self" {
                return self_class.map(|c| PyType::Named(c.to_owned()));
            }
            (!name.is_empty() && !py_is_builtin_type_name(name))
                .then(|| PyType::Named(name.to_owned()))
        }
        "attribute" => py_dotted_ident_chain(ty, source).map(PyType::Named),
        "member_type" => {
            // `typing.Optional[Order]` and `collections.abc.Iterator[OrderRepo]`
            // parse in tree-sitter-python as `member_type` whose trailing child is
            // a `generic_type` (wrapped in `type`).
            let mut cur = ty.walk();
            let parts: Vec<Node<'_>> = ty.named_children(&mut cur).collect();
            let last = parts.last().copied().map(py_unwrap_type_node)?;
            if matches!(last.kind(), "generic_type" | "subscript") {
                let mut prefix_parts = Vec::with_capacity(parts.len().saturating_sub(1));
                for &part in &parts[..parts.len() - 1] {
                    prefix_parts.push(py_dotted_ident_chain(py_unwrap_type_node(part), source)?);
                }
                let parsed = py_type_from_node(last, source, self_class, depth - 1)?;
                // Preserve module qualification on user generics (`pkg.Repo[Order]`),
                // while keeping unwrapped typing/stdlib wrappers clean (`typing.Optional[Order]` -> `Order`).
                if let PyType::Named(ref inner_name) = parsed
                    && !prefix_parts.is_empty()
                    && py_generic_parts(last, source).is_some_and(|(base, _)| {
                        let short = base.rsplit('.').next().unwrap_or(&base);
                        short == inner_name
                    })
                {
                    return Some(PyType::Named(format!(
                        "{}.{inner_name}",
                        prefix_parts.join(".")
                    )));
                }
                return Some(parsed);
            }
            py_dotted_ident_chain(ty, source).map(PyType::Named)
        }
        "string" => {
            let inner = literal(text(ty, source))?.trim();
            if inner == "Self" {
                return self_class.map(|c| PyType::Named(c.to_owned()));
            }
            (!inner.is_empty()
                && !py_is_builtin_type_name(inner)
                && inner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .then(|| PyType::Named(inner.to_owned()))
        }
        _ => None,
    }
}

fn py_ctor_call_type(call: Node<'_>, source: &str) -> Option<String> {
    if call.kind() != "call" {
        return None;
    }
    let func = call.child_by_field_name("function")?;
    match func.kind() {
        "identifier" => {
            let name = text(func, source);
            (is_upper_ident(name) && !py_is_builtin_type_name(name)).then(|| name.to_owned())
        }
        "attribute" => {
            let attr = text(func.child_by_field_name("attribute")?, source);
            if !is_upper_ident(attr) {
                return None;
            }
            py_dotted_ident_chain(func, source)
        }
        _ => None,
    }
}

fn py_pattern_binds(node: Node<'_>, name: &str, source: &str) -> bool {
    let mut found = false;
    walk(node, |n| {
        if !found && n.kind() == "identifier" && text(n, source) == name {
            found = true;
        }
    });
    found
}

fn py_as_pattern_parts(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    if node.kind() != "as_pattern" {
        return None;
    }
    let alias = node.child_by_field_name("alias")?;
    let target = if alias.kind() == "as_pattern_target" {
        alias.named_child(0).unwrap_or(alias)
    } else {
        alias
    };
    let expr = node.named_child(0)?;
    (expr != alias).then_some((expr, target))
}

fn py_with_statement_binding(
    with_stmt: Node<'_>,
    stop_before_byte: Option<usize>,
    name: &str,
    ctx: PyCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<PyType>> {
    let source = ctx.source;
    let mut wcur = with_stmt.walk();
    let clause = with_stmt
        .named_children(&mut wcur)
        .find(|c| c.kind() == "with_clause")?;
    let mut matched = None;
    let mut icur = clause.walk();
    for item in clause.named_children(&mut icur) {
        if item.kind() != "with_item" {
            continue;
        }
        if let Some(limit) = stop_before_byte
            && item.end_byte() > limit
        {
            break;
        }
        let Some(val) = item.child_by_field_name("value") else {
            continue;
        };
        let Some((ctx_expr, target)) = py_as_pattern_parts(val) else {
            continue;
        };
        if (target.kind() == "identifier" || target.kind() == "as_pattern_target")
            && text(target, source) == name
        {
            let ty = if depth > 0 {
                py_expr_type(ctx_expr, ctx_expr, ctx, depth - 1)
                    .and_then(|ty| ty.with_target_type())
            } else {
                py_simple_rhs_type(ctx_expr, source, &ctx.env.fn_returns)
                    .and_then(|ty| ty.with_target_type())
            };
            matched = Some(match ty {
                Some(ty) => BindingLookup::Typed(ty),
                None => BindingLookup::UntypedLocal,
            });
        } else if py_pattern_binds(target, name, source) {
            matched = Some(BindingLookup::UntypedLocal);
        }
    }
    matched
}

fn py_for_statement_binding(
    for_stmt: Node<'_>,
    name: &str,
    ctx: PyCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<PyType>> {
    let source = ctx.source;
    let left = for_stmt.child_by_field_name("left")?;
    let right = for_stmt.child_by_field_name("right")?;
    if left.kind() == "identifier" && text(left, source) == name {
        let ty = if depth > 0 {
            py_expr_type(right, for_stmt, ctx, depth - 1).and_then(|ty| ty.for_item_type())
        } else {
            None
        };
        return Some(match ty {
            Some(ty) => BindingLookup::Typed(ty),
            None => BindingLookup::UntypedLocal,
        });
    }
    if matches!(left.kind(), "pattern_list" | "tuple_pattern") {
        let mut lcur = left.walk();
        let elems: Vec<Node<'_>> = left.named_children(&mut lcur).collect();
        if let Some(idx) = elems
            .iter()
            .position(|n| n.kind() == "identifier" && text(*n, source) == name)
        {
            if depth > 0 && elems.len() == 2 {
                let right_unwrapped = py_unwrap_transparent(right);
                if right_unwrapped.kind() == "call"
                    && let Some(func) = right_unwrapped.child_by_field_name("function")
                {
                    if func.kind() == "attribute"
                        && func
                            .child_by_field_name("attribute")
                            .is_some_and(|a| text(a, source) == "items")
                        && let Some(obj) = func.child_by_field_name("object")
                        && let Some(PyType::Mapping { key, value }) =
                            py_expr_type(obj, for_stmt, ctx, depth - 1)
                    {
                        let picked = if idx == 0 { key } else { value };
                        return Some(match picked {
                            Some(t) => BindingLookup::Typed(PyType::Named(t)),
                            None => BindingLookup::UntypedLocal,
                        });
                    }
                    if func.kind() == "identifier"
                        && text(func, source) == "enumerate"
                        && idx == 1
                        && let Some(arg0) = right_unwrapped
                            .child_by_field_name("arguments")
                            .and_then(|a| a.named_child(0))
                        && let Some(item_ty) = py_expr_type(arg0, for_stmt, ctx, depth - 1)
                            .and_then(|ty| ty.for_item_type())
                    {
                        return Some(BindingLookup::Typed(item_ty));
                    }
                }
            }
            return Some(BindingLookup::UntypedLocal);
        }
    }
    if py_pattern_binds(left, name, source) {
        return Some(BindingLookup::UntypedLocal);
    }
    None
}

/// Checks for a nested `def name(...) -> Ret:` inside enclosing function blocks
/// (before `module`). Returns `Some(ret_ty)` if a nested definition is found
/// (which shadows any top-level function of the same name).
fn py_nested_def_return_type(from: Node<'_>, name: &str, source: &str) -> Option<Option<PyType>> {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if scope.kind() == "module" {
            break;
        }
        if scope.kind() == "block" {
            let mut cur = scope.walk();
            for stmt in scope.named_children(&mut cur) {
                if stmt.start_byte() >= child.start_byte() {
                    break;
                }
                let func = match stmt.kind() {
                    "function_definition" => stmt,
                    "decorated_definition" => match stmt.child_by_field_name("definition") {
                        Some(def) if def.kind() == "function_definition" => def,
                        _ => continue,
                    },
                    _ => continue,
                };
                if func
                    .child_by_field_name("name")
                    .is_some_and(|n| text(n, source) == name)
                {
                    let ret = func
                        .child_by_field_name("return_type")
                        .and_then(|r| py_type_from_node(r, source, None, MAX_TYPE_UNWRAP_DEPTH));
                    return Some(ret);
                }
            }
        }
        if scope.kind() == "class_definition" {
            child = scope;
            continue;
        }
        child = scope;
    }
    None
}

/// Checks whether `name` is bound as a local variable or parameter in any
/// enclosing scope strictly inside `module`.
fn py_is_locally_bound(from: Node<'_>, name: &str, source: &str) -> bool {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if scope.kind() == "module" {
            break;
        }
        match scope.kind() {
            "block" => {
                let mut cur = scope.walk();
                for stmt in scope.named_children(&mut cur) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    let assign = if stmt.kind() == "expression_statement" {
                        stmt.named_child(0)
                    } else {
                        Some(stmt)
                    };
                    if let Some(assign) = assign.filter(|n| n.kind() == "assignment")
                        && assign
                            .child_by_field_name("left")
                            .is_some_and(|l| py_pattern_binds(l, name, source))
                    {
                        return true;
                    }
                }
            }
            "with_statement" => {
                let mut wcur = scope.walk();
                if let Some(clause) = scope
                    .named_children(&mut wcur)
                    .find(|c| c.kind() == "with_clause")
                {
                    let mut icur = clause.walk();
                    for item in clause.named_children(&mut icur) {
                        if let Some(val) = item.child_by_field_name("value")
                            && let Some((_, target)) = py_as_pattern_parts(val)
                            && py_pattern_binds(target, name, source)
                        {
                            return true;
                        }
                    }
                }
            }
            "for_statement"
                if scope.child_by_field_name("right") != Some(child)
                    && scope
                        .child_by_field_name("left")
                        .is_some_and(|l| py_pattern_binds(l, name, source)) =>
            {
                return true;
            }
            "function_definition" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                    && py_pattern_binds(params, name, source)
                {
                    return true;
                }
            }
            _ => {}
        }
        child = scope;
    }
    false
}

fn py_binding_type(from: Node<'_>, name: &str, ctx: PyCtx<'_>, depth: u8) -> BindingLookup<PyType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "with_statement" => {
                let stop_before = if scope.child_by_field_name("body") == Some(child) {
                    None
                } else {
                    Some(from.start_byte())
                };
                if let Some(found) = py_with_statement_binding(scope, stop_before, name, ctx, depth)
                {
                    return found;
                }
            }
            "for_statement" => {
                if scope.child_by_field_name("body") == Some(child)
                    && let Some(found) = py_for_statement_binding(scope, name, ctx, depth)
                {
                    return found;
                }
            }
            "block" | "module" => {
                let mut cursor = scope.walk();
                let mut matched: Option<BindingLookup<PyType>> = None;
                for stmt in scope.named_children(&mut cursor) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    match stmt.kind() {
                        "with_statement" => {
                            if let Some(found) =
                                py_with_statement_binding(stmt, None, name, ctx, depth)
                            {
                                matched = Some(found);
                            }
                            continue;
                        }
                        "for_statement" => {
                            if let Some(found) = py_for_statement_binding(stmt, name, ctx, depth) {
                                matched = Some(found);
                            }
                            continue;
                        }
                        _ => {}
                    }
                    let assign = if stmt.kind() == "expression_statement" {
                        stmt.named_child(0)
                    } else {
                        Some(stmt)
                    };
                    let Some(assign) = assign.filter(|n| n.kind() == "assignment") else {
                        continue;
                    };
                    if let Some(left) = assign.child_by_field_name("left") {
                        if left.kind() == "identifier" && text(left, source) == name {
                            let self_cls = enclosing_py_class(assign, source);
                            let ty = assign
                                .child_by_field_name("type")
                                .and_then(|t| {
                                    py_type_from_node(
                                        t,
                                        source,
                                        self_cls.as_deref(),
                                        MAX_TYPE_UNWRAP_DEPTH,
                                    )
                                })
                                .or_else(|| {
                                    let right = assign.child_by_field_name("right")?;
                                    if depth > 0 {
                                        py_expr_type(right, assign, ctx, depth - 1)
                                    } else {
                                        py_simple_rhs_type(right, source, &ctx.env.fn_returns)
                                    }
                                });
                            matched = Some(match ty {
                                Some(ty) => BindingLookup::Typed(ty),
                                None => BindingLookup::UntypedLocal,
                            });
                        } else if py_pattern_binds(left, name, source) {
                            matched = Some(BindingLookup::UntypedLocal);
                        }
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "function_definition" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                {
                    let self_cls = enclosing_py_class(scope, source);
                    let mut cursor = params.walk();
                    for param in params.named_children(&mut cursor) {
                        match param.kind() {
                            "typed_parameter" => {
                                let mut pcur = param.walk();
                                let ident = param
                                    .named_children(&mut pcur)
                                    .find(|c| c.kind() == "identifier");
                                if ident.is_some_and(|i| text(i, source) == name) {
                                    return match param.child_by_field_name("type").and_then(|t| {
                                        py_type_from_node(
                                            t,
                                            source,
                                            self_cls.as_deref(),
                                            MAX_TYPE_UNWRAP_DEPTH,
                                        )
                                    }) {
                                        Some(ty) => BindingLookup::Typed(ty),
                                        None => BindingLookup::UntypedLocal,
                                    };
                                }
                            }
                            "typed_default_parameter" => {
                                if param
                                    .child_by_field_name("name")
                                    .is_some_and(|n| text(n, source) == name)
                                {
                                    return match param.child_by_field_name("type").and_then(|t| {
                                        py_type_from_node(
                                            t,
                                            source,
                                            self_cls.as_deref(),
                                            MAX_TYPE_UNWRAP_DEPTH,
                                        )
                                    }) {
                                        Some(ty) => BindingLookup::Typed(ty),
                                        None => BindingLookup::UntypedLocal,
                                    };
                                }
                            }
                            "identifier" if text(param, source) == name => {
                                return BindingLookup::UntypedLocal;
                            }
                            "default_parameter"
                                if param
                                    .child_by_field_name("name")
                                    .is_some_and(|n| text(n, source) == name) =>
                            {
                                return BindingLookup::UntypedLocal;
                            }
                            _ => {}
                        }
                    }
                }
            }
            "class_definition" => {
                // Python class bodies do not enclose method scopes.
                child = scope;
                continue;
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn py_self_field_type(from: Node<'_>, field: &str, ctx: PyCtx<'_>, depth: u8) -> Option<PyType> {
    let source = ctx.source;
    let class_name = enclosing_py_class(from, source)?;
    if let Some(found) = ctx
        .env
        .class_fields
        .get(&(class_name.clone(), field.to_owned()))
    {
        return found.clone();
    }
    // Fallback for assignments inside `__init__` whose RHS depends on local expressions.
    if depth == 0 {
        return None;
    }
    let mut node = from;
    let class_node = loop {
        node = node.parent()?;
        if node.kind() == "class_definition" {
            break node;
        }
    };
    let body = class_node.child_by_field_name("body")?;
    let mut cursor = body.walk();
    for item in body.named_children(&mut cursor) {
        let actual = if item.kind() == "decorated_definition" {
            item.child_by_field_name("definition").unwrap_or(item)
        } else {
            item
        };
        if actual.kind() == "function_definition"
            && actual
                .child_by_field_name("name")
                .is_some_and(|n| text(n, source) == "__init__")
            && let Some(init_body) = actual.child_by_field_name("body")
        {
            let mut found = None;
            walk(init_body, |n| {
                if found.is_some() || n.kind() != "assignment" {
                    return;
                }
                let Some(left) = n.child_by_field_name("left") else {
                    return;
                };
                if left.kind() == "attribute"
                    && left
                        .child_by_field_name("object")
                        .is_some_and(|o| o.kind() == "identifier" && text(o, source) == "self")
                    && left
                        .child_by_field_name("attribute")
                        .is_some_and(|a| text(a, source) == field)
                    && let Some(right) = n.child_by_field_name("right")
                {
                    found = py_expr_type(right, n, ctx, depth - 1);
                }
            });
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Go receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum GoType {
    Named(String),
    Slice(Box<GoType>),
    Map {
        key: Option<Box<GoType>>,
        value: Option<Box<GoType>>,
    },
}

impl GoType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            _ => None,
        }
    }
}

#[derive(Default)]
struct GoFileEnv {
    fn_returns: HashMap<String, Option<Vec<Option<GoType>>>>,
    method_returns: HashMap<(String, String), Option<Vec<Option<GoType>>>>,
    methods_by_type: HashMap<String, HashSet<String>>,
    struct_fields: HashMap<(String, String), Option<GoType>>,
    struct_embeds: HashMap<String, Vec<String>>,
}

#[derive(Clone, Copy)]
struct GoCtx<'a> {
    source: &'a str,
    imported_qualifiers: &'a HashSet<String>,
    env: &'a GoFileEnv,
}

impl GoFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        let mut cursor = root.walk();
        for item in root.named_children(&mut cursor) {
            match item.kind() {
                "function_declaration" => {
                    if let Some(name) = item
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                    {
                        let rets = go_result_types(item.child_by_field_name("result"), source);
                        if !rets.is_empty() {
                            insert_unique(&mut env.fn_returns, name.to_owned(), rets);
                        }
                    }
                }
                "method_declaration" => {
                    if let Some((_, recv_ty)) = go_method_receiver(item, source)
                        && let Some(mname) = item
                            .child_by_field_name("name")
                            .map(|n| text(n, source))
                            .filter(|n| !n.is_empty())
                    {
                        env.methods_by_type
                            .entry(recv_ty.clone())
                            .or_default()
                            .insert(mname.to_owned());
                        let rets = go_result_types(item.child_by_field_name("result"), source);
                        if !rets.is_empty() {
                            insert_unique(
                                &mut env.method_returns,
                                (recv_ty, mname.to_owned()),
                                rets,
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        walk(root, |node| {
            if node.kind() != "type_spec" {
                return;
            }
            let Some(struct_name) = node
                .child_by_field_name("name")
                .map(|n| text(n, source))
                .filter(|n| !n.is_empty())
            else {
                return;
            };
            let Some(ty) = node.child_by_field_name("type") else {
                return;
            };
            if ty.kind() != "struct_type" {
                return;
            }
            let mut sc = ty.walk();
            let Some(fields) = ty
                .named_children(&mut sc)
                .find(|c| c.kind() == "field_declaration_list")
            else {
                return;
            };
            let mut fcur = fields.walk();
            for fdecl in fields.named_children(&mut fcur) {
                if fdecl.kind() != "field_declaration" {
                    continue;
                }
                let Some(fty) = fdecl.child_by_field_name("type") else {
                    continue;
                };
                let mut ncur = fdecl.walk();
                let names: Vec<&str> = fdecl
                    .children_by_field_name("name", &mut ncur)
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    .collect();
                if names.is_empty() {
                    // Anonymous embedded field (`Store`, `*Store`, `*pkg.Store`).
                    if let Some(GoType::Named(embed_ty)) =
                        go_type_from_node(fty, source, MAX_TYPE_UNWRAP_DEPTH)
                    {
                        let implicit_field = embed_ty.rsplit('.').next().unwrap_or(&embed_ty);
                        insert_unique(
                            &mut env.struct_fields,
                            (struct_name.to_owned(), implicit_field.to_owned()),
                            GoType::Named(embed_ty.clone()),
                        );
                        if !embed_ty.contains('.') {
                            env.struct_embeds
                                .entry(struct_name.to_owned())
                                .or_default()
                                .push(embed_ty);
                        }
                    }
                } else if let Some(parsed) = go_type_from_node(fty, source, MAX_TYPE_UNWRAP_DEPTH) {
                    for fname in names {
                        insert_unique(
                            &mut env.struct_fields,
                            (struct_name.to_owned(), fname.to_owned()),
                            parsed.clone(),
                        );
                    }
                }
            }
        });

        env
    }

    fn has_method(&self, owner: &str, method: &str) -> bool {
        self.methods_by_type
            .get(owner)
            .is_some_and(|methods| methods.contains(method))
    }
}

fn go_is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "any"
            | "bool"
            | "byte"
            | "comparable"
            | "complex64"
            | "complex128"
            | "error"
            | "float32"
            | "float64"
            | "int"
            | "int8"
            | "int16"
            | "int32"
            | "int64"
            | "rune"
            | "string"
            | "uint"
            | "uint8"
            | "uint16"
            | "uint32"
            | "uint64"
            | "uintptr"
    )
}

fn go_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<GoType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "pointer_type" | "parenthesized_type" => {
            go_type_from_node(node.named_child(0)?, source, depth - 1)
        }
        "generic_type" => {
            let inner = node
                .child_by_field_name("type")
                .or_else(|| node.named_child(0))?;
            go_type_from_node(inner, source, depth - 1)
        }
        "type_identifier" => {
            let name = text(node, source);
            (!name.is_empty() && !go_is_builtin_type(name)).then(|| GoType::Named(name.to_owned()))
        }
        "qualified_type" => {
            let pkg = text(node.child_by_field_name("package")?, source);
            let name = text(node.child_by_field_name("name")?, source);
            (!pkg.is_empty() && !name.is_empty()).then(|| GoType::Named(format!("{pkg}.{name}")))
        }
        "slice_type" | "array_type" | "implicit_length_array_type" => {
            let elem = node.child_by_field_name("element")?;
            let inner = go_type_from_node(elem, source, depth - 1)?;
            Some(GoType::Slice(Box::new(inner)))
        }
        "map_type" => {
            let key = node
                .child_by_field_name("key")
                .and_then(|k| go_type_from_node(k, source, depth - 1))
                .map(Box::new);
            let value = node
                .child_by_field_name("value")
                .and_then(|v| go_type_from_node(v, source, depth - 1))
                .map(Box::new);
            (key.is_some() || value.is_some()).then_some(GoType::Map { key, value })
        }
        _ => None,
    }
}

fn go_result_types(result: Option<Node<'_>>, source: &str) -> Vec<Option<GoType>> {
    let Some(res) = result else {
        return Vec::new();
    };
    if res.kind() != "parameter_list" {
        return vec![go_type_from_node(res, source, MAX_TYPE_UNWRAP_DEPTH)];
    }
    let mut out = Vec::new();
    let mut cur = res.walk();
    for param in res.named_children(&mut cur) {
        if param.kind() != "parameter_declaration" {
            continue;
        }
        let ty = param
            .child_by_field_name("type")
            .and_then(|t| go_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
        let mut ncur = param.walk();
        let count = param
            .children_by_field_name("name", &mut ncur)
            .count()
            .max(1);
        for _ in 0..count {
            out.push(ty.clone());
        }
    }
    out
}

/// Resolves promoted methods across same-file Go struct embeddings:
/// - If `owner` directly defines `method` in this file, keep `owner`.
/// - Else if a unique embedded struct at the shallowest matching depth (up to 3
///   levels) defines `method` in this file, promote to that embedded struct.
/// - Else (ambiguous or not defined in this file), keep `owner` so cross-file
///   package method resolution in `index.rs` still works.
fn go_resolve_method_owner<'a>(env: &'a GoFileEnv, owner: &'a str, method: &str) -> &'a str {
    if owner.contains('.') || env.has_method(owner, method) {
        return owner;
    }
    let Some(initial) = env.struct_embeds.get(owner) else {
        return owner;
    };
    let mut visited: HashSet<&str> = HashSet::new();
    visited.insert(owner);
    let mut frontier: Vec<&str> = initial
        .iter()
        .map(String::as_str)
        .filter(|e| visited.insert(*e))
        .collect();
    for _ in 0..3 {
        if frontier.is_empty() {
            break;
        }
        let mut matches = Vec::new();
        let mut next_frontier = Vec::new();
        for &cand in &frontier {
            if env.has_method(cand, method) {
                matches.push(cand);
            }
            if let Some(sub) = env.struct_embeds.get(cand) {
                for embed in sub {
                    if visited.insert(embed.as_str()) {
                        next_frontier.push(embed.as_str());
                    }
                }
            }
        }
        if matches.len() == 1 {
            return matches[0];
        }
        if matches.len() > 1 {
            return owner;
        }
        frontier = next_frontier;
    }
    owner
}

/// Resolves direct or embedded-promoted struct field types in the same file.
fn go_resolve_field_type<'a>(env: &'a GoFileEnv, owner: &str, field: &str) -> Option<&'a GoType> {
    if owner.contains('.') {
        return None;
    }
    if let Some(found) = env.struct_fields.get(&(owner.to_owned(), field.to_owned())) {
        return found.as_ref();
    }
    let initial = env.struct_embeds.get(owner)?;
    let mut visited: HashSet<&str> = HashSet::new();
    visited.insert(owner);
    let mut frontier: Vec<&str> = initial
        .iter()
        .map(String::as_str)
        .filter(|e| visited.insert(*e))
        .collect();
    for _ in 0..3 {
        if frontier.is_empty() {
            break;
        }
        let mut matches: Vec<&GoType> = Vec::new();
        let mut next_frontier = Vec::new();
        for &cand in &frontier {
            if let Some(Some(ty)) = env.struct_fields.get(&(cand.to_owned(), field.to_owned())) {
                matches.push(ty);
            }
            if let Some(sub) = env.struct_embeds.get(cand) {
                for embed in sub {
                    if visited.insert(embed.as_str()) {
                        next_frontier.push(embed.as_str());
                    }
                }
            }
        }
        if matches.len() == 1 {
            return Some(matches[0]);
        }
        if matches.len() > 1 {
            return None;
        }
        frontier = next_frontier;
    }
    None
}

fn go_unwrap_parens(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        if node.kind() == "parenthesized_expression"
            && let Some(inner) = node.named_child(0)
        {
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn go_unwrap_expr<'a>(mut node: Node<'a>, source: &str) -> Node<'a> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "unary_expression"
                if matches!(text(node, source).as_bytes().first(), Some(b'&' | b'*')) =>
            {
                let Some(inner) = node.child_by_field_name("operand") else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn go_receiver_type(name_node: Node<'_>, ctx: GoCtx<'_>) -> Option<String> {
    let selector = name_node
        .parent()
        .filter(|sel| sel.kind() == "selector_expression")?;
    if selector.child_by_field_name("field") != Some(name_node) {
        return None;
    }
    let mut callee = selector;
    let mut call_parent = callee.parent()?;
    while call_parent.kind() == "parenthesized_expression" {
        callee = call_parent;
        call_parent = callee.parent()?;
    }
    if call_parent.kind() != "call_expression"
        || call_parent.child_by_field_name("function") != Some(callee)
    {
        return None;
    }
    let operand = selector.child_by_field_name("operand")?;
    let GoType::Named(owner) = go_expr_type(operand, call_parent, ctx, MAX_RECEIVER_DEPTH)? else {
        return None;
    };
    let method_name = text(name_node, ctx.source);
    Some(go_resolve_method_owner(ctx.env, &owner, method_name).to_owned())
}

fn go_call_return_types(
    call: Node<'_>,
    context: Node<'_>,
    ctx: GoCtx<'_>,
    depth: u8,
) -> Option<Vec<Option<GoType>>> {
    if depth == 0 {
        return None;
    }
    let source = ctx.source;
    let mut func = go_unwrap_parens(call.child_by_field_name("function")?);
    if func.kind() == "type_instantiation_expression" {
        func = func
            .child_by_field_name("type")
            .or_else(|| func.named_child(0))?;
    }
    match func.kind() {
        "identifier" => {
            let fn_name = text(func, source);
            if matches!(fn_name, "new" | "make")
                && let Some(first) = call
                    .child_by_field_name("arguments")
                    .and_then(|args| args.named_child(0))
            {
                return Some(vec![go_type_from_node(
                    first,
                    source,
                    MAX_TYPE_UNWRAP_DEPTH,
                )]);
            }
            if go_is_locally_bound(context, fn_name, source) {
                return None;
            }
            ctx.env.fn_returns.get(fn_name).and_then(|o| o.clone())
        }
        "selector_expression" => {
            let operand = func.child_by_field_name("operand")?;
            let method_name = text(func.child_by_field_name("field")?, source);
            let owner_ty = go_expr_type(operand, context, ctx, depth - 1)?;
            let owner = owner_ty.as_named()?;
            if owner.contains('.') {
                return None;
            }
            let resolved_owner = go_resolve_method_owner(ctx.env, owner, method_name);
            ctx.env
                .method_returns
                .get(&(resolved_owner.to_owned(), method_name.to_owned()))
                .and_then(|o| o.clone())
        }
        _ => None,
    }
}

fn go_expr_type(expr: Node<'_>, context: Node<'_>, ctx: GoCtx<'_>, depth: u8) -> Option<GoType> {
    let source = ctx.source;
    let expr = go_unwrap_expr(expr, source);
    match expr.kind() {
        "composite_literal" => go_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "type_assertion_expression" => go_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "identifier" => {
            let name = text(expr, source);
            match go_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => ctx
                    .imported_qualifiers
                    .contains(name)
                    .then(|| GoType::Named(name.to_owned())),
            }
        }
        "selector_expression" => {
            if depth == 0 {
                return None;
            }
            let operand = expr.child_by_field_name("operand")?;
            let field = text(expr.child_by_field_name("field")?, source);
            let owner_ty = go_expr_type(operand, context, ctx, depth - 1)?;
            let owner = owner_ty.as_named()?;
            go_resolve_field_type(ctx.env, owner, field).cloned()
        }
        "call_expression" => {
            let rets = go_call_return_types(expr, context, ctx, depth)?;
            if rets.len() == 1 {
                rets.into_iter().next().flatten()
            } else {
                None
            }
        }
        "index_expression" => {
            if depth == 0 {
                return None;
            }
            let operand = expr.child_by_field_name("operand")?;
            match go_expr_type(operand, context, ctx, depth - 1)? {
                GoType::Slice(elem) => Some(*elem),
                GoType::Map { value: Some(v), .. } => Some(*v),
                _ => None,
            }
        }
        "slice_expression" => {
            if depth == 0 {
                return None;
            }
            let operand = expr.child_by_field_name("operand")?;
            match go_expr_type(operand, context, ctx, depth - 1)? {
                ty @ GoType::Slice(_) => Some(ty),
                _ => None,
            }
        }
        _ => None,
    }
}

fn go_rhs_type_at(
    rhs_nodes: &[Node<'_>],
    lhs_len: usize,
    idx: usize,
    context: Node<'_>,
    ctx: GoCtx<'_>,
    depth: u8,
) -> Option<GoType> {
    if rhs_nodes.len() == lhs_len {
        let rhs = *rhs_nodes.get(idx)?;
        return go_expr_type(rhs, context, ctx, depth);
    }
    if rhs_nodes.len() == 1 && lhs_len > 1 {
        let rhs = go_unwrap_parens(rhs_nodes[0]);
        match rhs.kind() {
            "call_expression" => {
                let rets = go_call_return_types(rhs, context, ctx, depth)?;
                return rets.get(idx).cloned().flatten();
            }
            "index_expression" if idx == 0 && lhs_len == 2 => {
                return go_expr_type(rhs, context, ctx, depth);
            }
            "type_assertion_expression" if idx == 0 && lhs_len == 2 => {
                return rhs
                    .child_by_field_name("type")
                    .and_then(|t| go_type_from_node(t, ctx.source, MAX_TYPE_UNWRAP_DEPTH));
            }
            _ => {}
        }
    }
    None
}

fn go_short_var_lookup(
    decl: Node<'_>,
    name: &str,
    ctx: GoCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<GoType>> {
    if decl.kind() != "short_var_declaration" {
        return None;
    }
    let left = decl.child_by_field_name("left")?;
    let right = decl.child_by_field_name("right")?;
    let mut lcur = left.walk();
    let lhs_nodes: Vec<Node<'_>> = left.named_children(&mut lcur).collect();
    let idx = lhs_nodes
        .iter()
        .position(|n| n.kind() == "identifier" && text(*n, ctx.source) == name)?;
    let mut rcur = right.walk();
    let rhs_nodes: Vec<Node<'_>> = right.named_children(&mut rcur).collect();
    let ty = if depth > 0 {
        go_rhs_type_at(&rhs_nodes, lhs_nodes.len(), idx, decl, ctx, depth - 1)
    } else {
        None
    };
    Some(match ty {
        Some(ty) => BindingLookup::Typed(ty),
        None => BindingLookup::UntypedLocal,
    })
}

fn go_var_spec_lookup(
    spec: Node<'_>,
    name: &str,
    ctx: GoCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<GoType>> {
    let mut cursor = spec.walk();
    let names: Vec<Node<'_>> = spec.children_by_field_name("name", &mut cursor).collect();
    let idx = names.iter().position(|n| text(*n, ctx.source) == name)?;
    if let Some(ty) = spec.child_by_field_name("type") {
        return Some(
            match go_type_from_node(ty, ctx.source, MAX_TYPE_UNWRAP_DEPTH) {
                Some(t) => BindingLookup::Typed(t),
                None => BindingLookup::UntypedLocal,
            },
        );
    }
    if depth > 0
        && let Some(vals) = spec.child_by_field_name("value")
    {
        let mut vcur = vals.walk();
        let rhs_nodes: Vec<Node<'_>> = vals.named_children(&mut vcur).collect();
        if let Some(t) = go_rhs_type_at(&rhs_nodes, names.len(), idx, spec, ctx, depth - 1) {
            return Some(BindingLookup::Typed(t));
        }
    }
    Some(BindingLookup::UntypedLocal)
}

fn go_is_locally_bound(from: Node<'_>, name: &str, source: &str) -> bool {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if scope.kind() == "source_file" {
            break;
        }
        match scope.kind() {
            "statement_list" | "block" => {
                let mut cur = scope.walk();
                for stmt in scope.named_children(&mut cur) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    match stmt.kind() {
                        "short_var_declaration" => {
                            if let Some(left) = stmt.child_by_field_name("left") {
                                let mut lcur = left.walk();
                                if left
                                    .named_children(&mut lcur)
                                    .any(|n| n.kind() == "identifier" && text(n, source) == name)
                                {
                                    return true;
                                }
                            }
                        }
                        "var_declaration" => {
                            let mut vcur = stmt.walk();
                            for item in stmt.named_children(&mut vcur) {
                                let specs: Vec<Node<'_>> = if item.kind() == "var_spec" {
                                    vec![item]
                                } else if item.kind() == "var_spec_list" {
                                    let mut sc = item.walk();
                                    item.named_children(&mut sc).collect()
                                } else {
                                    Vec::new()
                                };
                                for spec in specs {
                                    let mut nc = spec.walk();
                                    if spec
                                        .children_by_field_name("name", &mut nc)
                                        .any(|n| text(n, source) == name)
                                    {
                                        return true;
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "for_statement" if scope.child_by_field_name("body") == Some(child) => {
                let mut fcur = scope.walk();
                for part in scope.named_children(&mut fcur) {
                    if part.kind() == "range_clause"
                        && let Some(left) = part.child_by_field_name("left")
                    {
                        let mut lcur = left.walk();
                        if left
                            .named_children(&mut lcur)
                            .any(|n| n.kind() == "identifier" && text(n, source) == name)
                        {
                            return true;
                        }
                    } else if part.kind() == "for_clause"
                        && let Some(init) = part
                            .child_by_field_name("initializer")
                            .filter(|i| i.kind() == "short_var_declaration")
                        && let Some(left) = init.child_by_field_name("left")
                    {
                        let mut lcur = left.walk();
                        if left
                            .named_children(&mut lcur)
                            .any(|n| n.kind() == "identifier" && text(n, source) == name)
                        {
                            return true;
                        }
                    }
                }
            }
            "if_statement" | "expression_switch_statement"
                if scope.child_by_field_name("initializer") != Some(child) =>
            {
                if let Some(init) = scope
                    .child_by_field_name("initializer")
                    .filter(|i| i.kind() == "short_var_declaration")
                    && let Some(left) = init.child_by_field_name("left")
                {
                    let mut lcur = left.walk();
                    if left
                        .named_children(&mut lcur)
                        .any(|n| n.kind() == "identifier" && text(n, source) == name)
                    {
                        return true;
                    }
                }
            }
            "function_declaration" | "method_declaration" | "func_literal" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        let mut ncur = param.walk();
                        if param
                            .children_by_field_name("name", &mut ncur)
                            .any(|n| text(n, source) == name)
                        {
                            return true;
                        }
                    }
                }
                if scope.kind() == "method_declaration"
                    && let Some((Some(recv_var), _)) = go_method_receiver(scope, source)
                    && recv_var == name
                {
                    return true;
                }
            }
            _ => {}
        }
        child = scope;
    }
    false
}

fn go_binding_type(from: Node<'_>, name: &str, ctx: GoCtx<'_>, depth: u8) -> BindingLookup<GoType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "statement_list" | "block" | "source_file" => {
                let mut cursor = scope.walk();
                let mut matched: Option<BindingLookup<GoType>> = None;
                for stmt in scope.named_children(&mut cursor) {
                    if scope.kind() != "source_file" && stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    match stmt.kind() {
                        "short_var_declaration" => {
                            if let Some(res) = go_short_var_lookup(stmt, name, ctx, depth) {
                                matched = Some(res);
                            }
                        }
                        "var_declaration" => {
                            let mut vcur = stmt.walk();
                            for item in stmt.named_children(&mut vcur) {
                                if item.kind() == "var_spec" {
                                    if let Some(res) = go_var_spec_lookup(item, name, ctx, depth) {
                                        matched = Some(res);
                                    }
                                } else if item.kind() == "var_spec_list" {
                                    let mut scur = item.walk();
                                    for spec in item.named_children(&mut scur) {
                                        if spec.kind() == "var_spec"
                                            && let Some(res) =
                                                go_var_spec_lookup(spec, name, ctx, depth)
                                        {
                                            matched = Some(res);
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "for_statement" if scope.child_by_field_name("body") == Some(child) => {
                let mut fcur = scope.walk();
                for part in scope.named_children(&mut fcur) {
                    if part.kind() == "range_clause" {
                        if let Some(left) = part.child_by_field_name("left") {
                            let mut lcur = left.walk();
                            let lhs_nodes: Vec<Node<'_>> = left.named_children(&mut lcur).collect();
                            if let Some(idx) = lhs_nodes
                                .iter()
                                .position(|n| n.kind() == "identifier" && text(*n, source) == name)
                            {
                                let inferred = if depth > 0
                                    && let Some(right) = part.child_by_field_name("right")
                                {
                                    match go_expr_type(right, scope, ctx, depth - 1) {
                                        Some(GoType::Slice(elem)) if idx == 1 => Some(*elem),
                                        Some(GoType::Map { key, value }) => {
                                            if idx == 0 {
                                                key.map(|k| *k)
                                            } else if idx == 1 {
                                                value.map(|v| *v)
                                            } else {
                                                None
                                            }
                                        }
                                        _ => None,
                                    }
                                } else {
                                    None
                                };
                                return match inferred {
                                    Some(ty) => BindingLookup::Typed(ty),
                                    None => BindingLookup::UntypedLocal,
                                };
                            }
                        }
                    } else if part.kind() == "for_clause"
                        && let Some(init) = part.child_by_field_name("initializer")
                        && let Some(res) = go_short_var_lookup(init, name, ctx, depth)
                    {
                        return res;
                    }
                }
            }
            "if_statement" | "expression_switch_statement"
                if scope.child_by_field_name("initializer") != Some(child) =>
            {
                if let Some(init) = scope.child_by_field_name("initializer")
                    && let Some(res) = go_short_var_lookup(init, name, ctx, depth)
                {
                    return res;
                }
            }
            "function_declaration" | "method_declaration" | "func_literal" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                {
                    let mut cursor = params.walk();
                    for param in params.named_children(&mut cursor) {
                        match param.kind() {
                            "parameter_declaration" => {
                                let mut ncur = param.walk();
                                let found_param = param
                                    .children_by_field_name("name", &mut ncur)
                                    .any(|n| text(n, source) == name);
                                if found_param {
                                    return match param.child_by_field_name("type").and_then(|t| {
                                        go_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                    }) {
                                        Some(ty) => BindingLookup::Typed(ty),
                                        None => BindingLookup::UntypedLocal,
                                    };
                                }
                            }
                            "variadic_parameter_declaration" => {
                                if param
                                    .child_by_field_name("name")
                                    .is_some_and(|n| text(n, source) == name)
                                {
                                    return match param.child_by_field_name("type").and_then(|t| {
                                        go_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                            .map(|elem| GoType::Slice(Box::new(elem)))
                                    }) {
                                        Some(ty) => BindingLookup::Typed(ty),
                                        None => BindingLookup::UntypedLocal,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if scope.kind() == "method_declaration"
                    && let Some((Some(recv_var), recv_ty)) = go_method_receiver(scope, source)
                    && recv_var == name
                {
                    return BindingLookup::Typed(GoType::Named(recv_ty));
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

// ---------------------------------------------------------------------------
// Java receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum JavaType {
    Named(String),
    Optional(Box<JavaType>),
    Future(Box<JavaType>),
    Collection(Box<JavaType>),
}

impl JavaType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            _ => None,
        }
    }
}

#[derive(Default)]
struct JavaFileEnv {
    method_returns: HashMap<(String, String), Option<JavaType>>,
    class_fields: HashMap<(String, String), Option<JavaType>>,
    superclasses: HashMap<String, Option<String>>,
}

#[derive(Clone, Copy)]
struct JavaCtx<'a> {
    source: &'a str,
    env: &'a JavaFileEnv,
}

impl JavaFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        walk(root, |node| {
            if !matches!(
                node.kind(),
                "class_declaration"
                    | "record_declaration"
                    | "interface_declaration"
                    | "enum_declaration"
            ) {
                return;
            }
            let Some(owner) = node
                .child_by_field_name("name")
                .map(|n| text(n, source))
                .filter(|n| !n.is_empty())
            else {
                return;
            };
            if node.kind() == "class_declaration"
                && let Some(sup) = java_superclass_from_decl(node, source)
            {
                insert_unique(&mut env.superclasses, owner.to_owned(), sup);
            }
            if node.kind() == "record_declaration"
                && let Some(params) = node.child_by_field_name("parameters")
            {
                let mut pcur = params.walk();
                for param in params.named_children(&mut pcur) {
                    if param.kind() == "formal_parameter"
                        && let Some(pname) = param
                            .child_by_field_name("name")
                            .map(|n| text(n, source))
                            .filter(|n| !n.is_empty())
                        && let Some(ty) = param
                            .child_by_field_name("type")
                            .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                    {
                        insert_unique(
                            &mut env.class_fields,
                            (owner.to_owned(), pname.to_owned()),
                            ty.clone(),
                        );
                        insert_unique(
                            &mut env.method_returns,
                            (owner.to_owned(), pname.to_owned()),
                            ty,
                        );
                    }
                }
            }
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            let mut bcur = body.walk();
            for member in body.named_children(&mut bcur) {
                if member.kind() == "enum_body_declarations" {
                    let mut ecur = member.walk();
                    for inner in member.named_children(&mut ecur) {
                        env.index_member(owner, inner, source);
                    }
                } else {
                    env.index_member(owner, member, source);
                }
            }
        });
        env
    }

    fn index_member(&mut self, owner: &str, member: Node<'_>, source: &str) {
        match member.kind() {
            "field_declaration" | "constant_declaration" => {
                let Some(ty) = member
                    .child_by_field_name("type")
                    .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                else {
                    return;
                };
                let mut dcur = member.walk();
                for decl in member.children_by_field_name("declarator", &mut dcur) {
                    if let Some(fname) = decl
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                    {
                        let effective_ty = if decl.child_by_field_name("dimensions").is_some() {
                            JavaType::Collection(Box::new(ty.clone()))
                        } else {
                            ty.clone()
                        };
                        insert_unique(
                            &mut self.class_fields,
                            (owner.to_owned(), fname.to_owned()),
                            effective_ty,
                        );
                    }
                }
            }
            "method_declaration" => {
                let Some(mname) = member
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                if let Some(ty) = member
                    .child_by_field_name("type")
                    .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                {
                    let effective_ty = if member.child_by_field_name("dimensions").is_some() {
                        JavaType::Collection(Box::new(ty))
                    } else {
                        ty
                    };
                    insert_unique(
                        &mut self.method_returns,
                        (owner.to_owned(), mname.to_owned()),
                        effective_ty,
                    );
                }
            }
            _ => {}
        }
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<JavaType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self
                .method_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }

    fn lookup_field(&self, owner: &str, field: &str) -> Option<JavaType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self.class_fields.get(&(cur.to_owned(), field.to_owned())) {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }
}

fn java_is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "var"
            | "void"
            | "boolean"
            | "byte"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "char"
            | "Object"
            | "String"
            | "CharSequence"
            | "Boolean"
            | "Byte"
            | "Short"
            | "Integer"
            | "Long"
            | "Float"
            | "Double"
            | "Character"
            | "Number"
            | "Void"
            | "Class"
            | "Optional"
            | "CompletableFuture"
            | "CompletionStage"
            | "Future"
            | "List"
            | "Set"
            | "Collection"
            | "Iterable"
            | "Iterator"
            | "Stream"
            | "Map"
            | "ArrayList"
            | "LinkedList"
            | "HashSet"
            | "TreeSet"
            | "LinkedHashSet"
            | "Queue"
            | "Deque"
            | "ArrayDeque"
            | "CopyOnWriteArrayList"
            | "NavigableSet"
            | "SortedSet"
            | "EnumSet"
    )
}

fn java_leaf_type_name<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        match node.kind() {
            "annotated_type" => {
                let mut cur = node.walk();
                node = node
                    .named_children(&mut cur)
                    .find(|c| !matches!(c.kind(), "annotation" | "marker_annotation"))?;
            }
            "generic_type" => node = node.named_child(0)?,
            "scoped_type_identifier" => {
                let mut cur = node.walk();
                node = node
                    .named_children(&mut cur)
                    .filter(|c| c.kind() == "type_identifier")
                    .last()?;
            }
            "type_identifier" => {
                let name = text(node, source);
                return (!name.is_empty()).then_some(name);
            }
            _ => return None,
        }
    }
    None
}

fn java_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<JavaType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "annotated_type" => {
            let mut cur = node.walk();
            let inner = node
                .named_children(&mut cur)
                .find(|c| !matches!(c.kind(), "annotation" | "marker_annotation"))?;
            java_type_from_node(inner, source, depth - 1)
        }
        "array_type" => {
            let elem = node.child_by_field_name("element")?;
            let inner = java_type_from_node(elem, source, depth - 1)?;
            Some(JavaType::Collection(Box::new(inner)))
        }
        "generic_type" => {
            let base = java_leaf_type_name(node.named_child(0)?, source)?;
            let mut cur = node.walk();
            let first_arg = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "type_arguments")
                .and_then(|ta| ta.named_child(0));
            match base {
                "Optional" => {
                    let inner = java_type_from_node(first_arg?, source, depth - 1)?;
                    Some(JavaType::Optional(Box::new(inner)))
                }
                "CompletableFuture" | "CompletionStage" | "Future" => {
                    let inner = java_type_from_node(first_arg?, source, depth - 1)?;
                    Some(JavaType::Future(Box::new(inner)))
                }
                "List"
                | "Set"
                | "Collection"
                | "Iterable"
                | "Iterator"
                | "Stream"
                | "ArrayList"
                | "LinkedList"
                | "HashSet"
                | "TreeSet"
                | "LinkedHashSet"
                | "Queue"
                | "Deque"
                | "ArrayDeque"
                | "CopyOnWriteArrayList"
                | "NavigableSet"
                | "SortedSet"
                | "EnumSet" => {
                    let inner = java_type_from_node(first_arg?, source, depth - 1)?;
                    Some(JavaType::Collection(Box::new(inner)))
                }
                other => (!java_is_builtin_type(other)).then(|| JavaType::Named(other.to_owned())),
            }
        }
        "scoped_type_identifier" | "type_identifier" => {
            let leaf = java_leaf_type_name(node, source)?;
            (!java_is_builtin_type(leaf)).then(|| JavaType::Named(leaf.to_owned()))
        }
        _ => None,
    }
}

fn java_superclass_from_decl(class_decl: Node<'_>, source: &str) -> Option<String> {
    let sup = class_decl.child_by_field_name("superclass")?;
    let mut cur = sup.walk();
    let ty = sup.named_children(&mut cur).next()?;
    let leaf = java_leaf_type_name(ty, source)?;
    (!java_is_builtin_type(leaf)).then(|| leaf.to_owned())
}

fn java_superclass_of(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "class_declaration" {
            return java_superclass_from_decl(parent, source);
        }
        if matches!(
            parent.kind(),
            "record_declaration" | "enum_declaration" | "interface_declaration"
        ) {
            return None;
        }
        node = parent;
    }
    None
}

fn enclosing_java_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "class_declaration"
                | "record_declaration"
                | "enum_declaration"
                | "interface_declaration"
        ) {
            return parent
                .child_by_field_name("name")
                .map(|n| text(n, source).to_owned());
        }
        node = parent;
    }
    None
}

fn java_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        if node.kind() == "parenthesized_expression" {
            let Some(inner) = node.named_child(0) else {
                break;
            };
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn java_callback_element_type(lambda: Node<'_>, ctx: JavaCtx<'_>, depth: u8) -> Option<JavaType> {
    if depth == 0 {
        return None;
    }
    let mut arg = lambda;
    while let Some(parent) = arg
        .parent()
        .filter(|p| p.kind() == "parenthesized_expression")
    {
        arg = parent;
    }
    let args = arg.parent().filter(|p| p.kind() == "argument_list")?;
    if args.named_child(0) != Some(arg) {
        return None;
    }
    let call = args.parent().filter(|p| {
        p.kind() == "method_invocation" && p.child_by_field_name("arguments") == Some(args)
    })?;
    let method = text(call.child_by_field_name("name")?, ctx.source);
    let obj = call.child_by_field_name("object")?;
    let recv_ty = java_expr_type(obj, call, ctx, depth - 1)?;
    match recv_ty {
        JavaType::Collection(inner)
            if matches!(
                method,
                "map"
                    | "flatMap"
                    | "filter"
                    | "forEach"
                    | "forEachOrdered"
                    | "peek"
                    | "anyMatch"
                    | "allMatch"
                    | "noneMatch"
                    | "takeWhile"
                    | "dropWhile"
                    | "removeIf"
            ) =>
        {
            Some(*inner)
        }
        JavaType::Optional(inner)
            if matches!(
                method,
                "map" | "flatMap" | "filter" | "ifPresent" | "ifPresentOrElse"
            ) =>
        {
            Some(*inner)
        }
        JavaType::Future(inner)
            if matches!(
                method,
                "thenApply"
                    | "thenApplyAsync"
                    | "thenAccept"
                    | "thenAcceptAsync"
                    | "thenCompose"
                    | "thenComposeAsync"
            ) =>
        {
            Some(*inner)
        }
        _ => None,
    }
}

fn java_var_decl_lookup(
    decl_stmt: Node<'_>,
    name: &str,
    ctx: JavaCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<JavaType>> {
    let source = ctx.source;
    let mut dcur = decl_stmt.walk();
    for decl in decl_stmt.children_by_field_name("declarator", &mut dcur) {
        if decl
            .child_by_field_name("name")
            .is_some_and(|n| text(n, source) == name)
        {
            let explicit = decl_stmt
                .child_by_field_name("type")
                .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                .map(|ty| {
                    if decl.child_by_field_name("dimensions").is_some() {
                        JavaType::Collection(Box::new(ty))
                    } else {
                        ty
                    }
                });
            let ty = explicit.or_else(|| {
                let val = decl.child_by_field_name("value")?;
                if depth > 0 {
                    java_expr_type(val, decl_stmt, ctx, depth - 1)
                } else {
                    (val.kind() == "object_creation_expression")
                        .then(|| val.child_by_field_name("type"))
                        .flatten()
                        .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                }
            });
            return Some(match ty {
                Some(t) => BindingLookup::Typed(t),
                None => BindingLookup::UntypedLocal,
            });
        }
    }
    None
}

fn java_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: JavaCtx<'_>,
    depth: u8,
) -> BindingLookup<JavaType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "block" | "switch_block_statement_group" => {
                let mut cursor = scope.walk();
                let mut matched: Option<BindingLookup<JavaType>> = None;
                for stmt in scope.named_children(&mut cursor) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if stmt.kind() == "local_variable_declaration"
                        && let Some(res) = java_var_decl_lookup(stmt, name, ctx, depth)
                    {
                        matched = Some(res);
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "enhanced_for_statement"
                if scope.child_by_field_name("value") != Some(child)
                    && scope
                        .child_by_field_name("name")
                        .is_some_and(|n| text(n, source) == name) =>
            {
                let explicit = scope
                    .child_by_field_name("type")
                    .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                    .map(|ty| {
                        if scope.child_by_field_name("dimensions").is_some() {
                            JavaType::Collection(Box::new(ty))
                        } else {
                            ty
                        }
                    });
                let ty = explicit.or_else(|| {
                    if depth == 0 {
                        return None;
                    }
                    let val = scope.child_by_field_name("value")?;
                    match java_expr_type(val, scope, ctx, depth - 1)? {
                        JavaType::Collection(inner) => Some(*inner),
                        _ => None,
                    }
                });
                return match ty {
                    Some(t) => BindingLookup::Typed(t),
                    None => BindingLookup::UntypedLocal,
                };
            }
            "for_statement" if scope.child_by_field_name("body") == Some(child) => {
                let mut cur = scope.walk();
                for init in scope.children_by_field_name("init", &mut cur) {
                    if init.kind() == "local_variable_declaration"
                        && let Some(res) = java_var_decl_lookup(init, name, ctx, depth)
                    {
                        return res;
                    }
                }
            }
            "try_with_resources_statement"
                if scope.child_by_field_name("resources") != Some(child) =>
            {
                if let Some(resources) = scope.child_by_field_name("resources") {
                    let mut rcur = resources.walk();
                    for res in resources.named_children(&mut rcur) {
                        if res.kind() == "resource"
                            && res
                                .child_by_field_name("name")
                                .is_some_and(|n| text(n, source) == name)
                        {
                            let ty = res
                                .child_by_field_name("type")
                                .and_then(|t| java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                                .or_else(|| {
                                    let val = res.child_by_field_name("value")?;
                                    (depth > 0)
                                        .then(|| java_expr_type(val, scope, ctx, depth - 1))
                                        .flatten()
                                });
                            return match ty {
                                Some(t) => BindingLookup::Typed(t),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                    }
                }
            }
            "catch_clause" => {
                let mut cur = scope.walk();
                for ch in scope.named_children(&mut cur) {
                    if ch.kind() == "catch_formal_parameter"
                        && ch != child
                        && ch
                            .child_by_field_name("name")
                            .is_some_and(|n| text(n, source) == name)
                    {
                        let mut ccur = ch.walk();
                        let catch_ty = ch
                            .named_children(&mut ccur)
                            .find(|c| c.kind() == "catch_type");
                        let ty = catch_ty.and_then(|ct| {
                            let mut tcur = ct.walk();
                            let tys: Vec<Node<'_>> = ct.named_children(&mut tcur).collect();
                            (tys.len() == 1)
                                .then(|| java_type_from_node(tys[0], source, MAX_TYPE_UNWRAP_DEPTH))
                                .flatten()
                        });
                        return match ty {
                            Some(t) => BindingLookup::Typed(t),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                }
            }
            "lambda_expression" if scope.child_by_field_name("parameters") != Some(child) => {
                if let Some(params) = scope.child_by_field_name("parameters") {
                    match params.kind() {
                        "identifier" if text(params, source) == name => {
                            return match java_callback_element_type(scope, ctx, depth) {
                                Some(ty) => BindingLookup::Typed(ty),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                        "inferred_parameters" => {
                            let mut pcur = params.walk();
                            let ids: Vec<Node<'_>> = params
                                .named_children(&mut pcur)
                                .filter(|c| c.kind() == "identifier")
                                .collect();
                            if let Some(pos) = ids.iter().position(|n| text(*n, source) == name) {
                                let inferred = (pos == 0 && ids.len() == 1)
                                    .then(|| java_callback_element_type(scope, ctx, depth))
                                    .flatten();
                                return match inferred {
                                    Some(ty) => BindingLookup::Typed(ty),
                                    None => BindingLookup::UntypedLocal,
                                };
                            }
                        }
                        "formal_parameters" => {
                            let mut pcur = params.walk();
                            for param in params.named_children(&mut pcur) {
                                if param.kind() == "formal_parameter"
                                    && param
                                        .child_by_field_name("name")
                                        .is_some_and(|n| text(n, source) == name)
                                {
                                    let ty = param.child_by_field_name("type").and_then(|t| {
                                        java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                    });
                                    return match ty {
                                        Some(t) => BindingLookup::Typed(t),
                                        None => BindingLookup::UntypedLocal,
                                    };
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "method_declaration"
            | "constructor_declaration"
            | "compact_constructor_declaration" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                {
                    let mut cursor = params.walk();
                    for param in params.named_children(&mut cursor) {
                        match param.kind() {
                            "formal_parameter"
                                if param
                                    .child_by_field_name("name")
                                    .is_some_and(|n| text(n, source) == name) =>
                            {
                                let ty = param
                                    .child_by_field_name("type")
                                    .and_then(|t| {
                                        java_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                    })
                                    .map(|ty| {
                                        if param.child_by_field_name("dimensions").is_some() {
                                            JavaType::Collection(Box::new(ty))
                                        } else {
                                            ty
                                        }
                                    });
                                return match ty {
                                    Some(t) => BindingLookup::Typed(t),
                                    None => BindingLookup::UntypedLocal,
                                };
                            }
                            "spread_parameter" => {
                                let mut scur = param.walk();
                                let decl = param
                                    .named_children(&mut scur)
                                    .find(|c| c.kind() == "variable_declarator");
                                if decl
                                    .and_then(|d| d.child_by_field_name("name"))
                                    .is_some_and(|n| text(n, source) == name)
                                {
                                    let mut tcur = param.walk();
                                    let ty = param
                                        .named_children(&mut tcur)
                                        .find_map(|c| {
                                            java_type_from_node(c, source, MAX_TYPE_UNWRAP_DEPTH)
                                        })
                                        .map(|elem| JavaType::Collection(Box::new(elem)));
                                    return match ty {
                                        Some(t) => BindingLookup::Typed(t),
                                        None => BindingLookup::UntypedLocal,
                                    };
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "class_declaration"
            | "record_declaration"
            | "enum_declaration"
            | "interface_declaration" => {
                if let Some(owner) = scope
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    && let Some(ty) = ctx.env.lookup_field(owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn java_expr_type(
    expr: Node<'_>,
    context: Node<'_>,
    ctx: JavaCtx<'_>,
    depth: u8,
) -> Option<JavaType> {
    let expr = java_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "this" => enclosing_java_type(context, source).map(JavaType::Named),
        "super" => java_superclass_of(context, source).map(JavaType::Named),
        "object_creation_expression" => java_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "cast_expression" => java_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "array_access" => {
            if depth == 0 {
                return None;
            }
            let arr = expr.child_by_field_name("array")?;
            match java_expr_type(arr, context, ctx, depth - 1)? {
                JavaType::Collection(inner) => Some(*inner),
                _ => None,
            }
        }
        "identifier" => {
            let name = text(expr, source);
            match java_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => (is_upper_ident(name) && !java_is_builtin_type(name))
                    .then(|| JavaType::Named(name.to_owned())),
            }
        }
        "field_access" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            let field = text(expr.child_by_field_name("field")?, source);
            let owner_ty = java_expr_type(obj, context, ctx, depth - 1)?;
            let owner = owner_ty.as_named()?;
            ctx.env.lookup_field(owner, field)
        }
        "method_invocation" => {
            if depth == 0 {
                return None;
            }
            let mname = text(expr.child_by_field_name("name")?, source);
            if let Some(obj) = expr.child_by_field_name("object") {
                let recv_ty = java_expr_type(obj, context, ctx, depth - 1)?;
                match recv_ty {
                    JavaType::Optional(inner) => match mname {
                        "get" | "orElseThrow" | "orElse" | "orElseGet" => Some(*inner),
                        "filter" | "or" => Some(JavaType::Optional(inner)),
                        "stream" => Some(JavaType::Collection(inner)),
                        _ => None,
                    },
                    JavaType::Future(inner) => match mname {
                        "join" | "get" | "getNow" | "resultNow" => Some(*inner),
                        "orTimeout" | "completeOnTimeout" | "exceptionally" => {
                            Some(JavaType::Future(inner))
                        }
                        _ => None,
                    },
                    JavaType::Collection(inner) => match mname {
                        "stream" | "parallelStream" | "filter" | "sorted" | "distinct"
                        | "limit" | "skip" | "takeWhile" | "dropWhile" | "unordered"
                        | "sequential" | "parallel" | "subList" | "toList" | "reversed"
                        | "iterator" | "spliterator" => Some(JavaType::Collection(inner)),
                        "peek" => {
                            let arg_count = expr
                                .child_by_field_name("arguments")
                                .map_or(0, |a| a.named_child_count());
                            if arg_count == 0 {
                                Some(*inner)
                            } else {
                                Some(JavaType::Collection(inner))
                            }
                        }
                        "findFirst" | "findAny" | "min" | "max" => Some(JavaType::Optional(inner)),
                        "get" | "getFirst" | "getLast" | "first" | "last" | "next" | "poll"
                        | "pollFirst" | "pollLast" | "remove" | "removeFirst" | "removeLast"
                        | "element" => Some(*inner),
                        _ => None,
                    },
                    JavaType::Named(owner) => ctx.env.lookup_method(&owner, mname),
                }
            } else {
                // Bare call inside a class/record/interface/enum (`getService().getRepo().save()`).
                let mut cur = context;
                while let Some(parent) = cur.parent() {
                    if matches!(
                        parent.kind(),
                        "class_declaration"
                            | "record_declaration"
                            | "enum_declaration"
                            | "interface_declaration"
                    ) && let Some(owner) = parent
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = ctx.env.lookup_method(owner, mname)
                    {
                        return Some(ret);
                    }
                    cur = parent;
                }
                None
            }
        }
        _ => None,
    }
}

fn java_receiver_type(name_node: Node<'_>, ctx: JavaCtx<'_>) -> Option<String> {
    let call = name_node
        .parent()
        .filter(|n| n.kind() == "method_invocation")?;
    if call.child_by_field_name("name") != Some(name_node) {
        return None;
    }
    let object = call.child_by_field_name("object")?;
    java_expr_type(object, call, ctx, MAX_RECEIVER_DEPTH)?
        .as_named()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// C# call receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum CSharpType {
    Named(String),
    Task(Box<CSharpType>),
    Nullable(Box<CSharpType>),
    Collection(Box<CSharpType>),
}

impl CSharpType {
    fn unwrap_nullable(&self) -> &Self {
        let mut cur = self;
        for _ in 0..MAX_TYPE_UNWRAP_DEPTH {
            match cur {
                Self::Nullable(inner) => cur = inner,
                _ => break,
            }
        }
        cur
    }

    fn as_named(&self) -> Option<&str> {
        match self.unwrap_nullable() {
            Self::Named(name) => Some(name),
            _ => None,
        }
    }
}

#[derive(Default)]
struct CSharpFileEnv {
    method_returns: HashMap<(String, String), Option<CSharpType>>,
    member_fields: HashMap<(String, String), Option<CSharpType>>,
    base_classes: HashMap<String, Option<String>>,
    interfaces: HashSet<String>,
}

#[derive(Clone, Copy)]
struct CSharpCtx<'a> {
    source: &'a str,
    env: &'a CSharpFileEnv,
}

impl CSharpFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        // First pass: collect interface names declared in this file so `base_list`
        // can tell classes apart from interfaces.
        walk(root, |node| {
            if node.kind() == "interface_declaration"
                && let Some(name) = csharp_decl_owner_name(node, source)
            {
                if let Some(leaf) = name.rsplit('.').next() {
                    env.interfaces.insert(leaf.to_owned());
                }
                env.interfaces.insert(name);
            }
        });
        walk(root, |node| {
            if !matches!(
                node.kind(),
                "class_declaration"
                    | "struct_declaration"
                    | "record_declaration"
                    | "interface_declaration"
            ) {
                return;
            }
            let Some(owner) = csharp_decl_owner_name(node, source) else {
                return;
            };
            if matches!(node.kind(), "class_declaration" | "record_declaration")
                && let Some(base) = csharp_base_from_decl(node, source, &env.interfaces)
            {
                insert_unique(&mut env.base_classes, owner.clone(), base);
            }
            // Primary constructor / positional record parameters (`class C(OrderRepo repo)` / `record R(OrderRepo Repo)`).
            let mut ncur = node.walk();
            for ch in node.named_children(&mut ncur) {
                if ch.kind() == "parameter_list" {
                    let mut pcur = ch.walk();
                    for param in ch.named_children(&mut pcur) {
                        if param.kind() == "parameter"
                            && let Some(pname) = param
                                .child_by_field_name("name")
                                .map(|n| text(n, source))
                                .filter(|n| !n.is_empty())
                            && let Some(ty) = param.child_by_field_name("type").and_then(|t| {
                                csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                            })
                        {
                            insert_unique(
                                &mut env.member_fields,
                                (owner.clone(), pname.to_owned()),
                                ty,
                            );
                        }
                    }
                }
            }
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            let mut bcur = body.walk();
            for member in body.named_children(&mut bcur) {
                match member.kind() {
                    "field_declaration" => {
                        let mut fcur = member.walk();
                        for child in member.named_children(&mut fcur) {
                            if child.kind() != "variable_declaration" {
                                continue;
                            }
                            let Some(ty) = child.child_by_field_name("type").and_then(|t| {
                                csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                            }) else {
                                continue;
                            };
                            let mut dcur = child.walk();
                            for decl in child.named_children(&mut dcur) {
                                if decl.kind() == "variable_declarator"
                                    && let Some(fname) = decl
                                        .child_by_field_name("name")
                                        .map(|n| text(n, source))
                                        .filter(|n| !n.is_empty())
                                {
                                    insert_unique(
                                        &mut env.member_fields,
                                        (owner.clone(), fname.to_owned()),
                                        ty.clone(),
                                    );
                                }
                            }
                        }
                    }
                    "property_declaration" => {
                        if let Some(pname) = member
                            .child_by_field_name("name")
                            .map(|n| text(n, source))
                            .filter(|n| !n.is_empty())
                            && let Some(ty) = member.child_by_field_name("type").and_then(|t| {
                                csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                            })
                        {
                            insert_unique(
                                &mut env.member_fields,
                                (owner.clone(), pname.to_owned()),
                                ty,
                            );
                        }
                    }
                    "method_declaration" => {
                        if let Some(mname) = member
                            .child_by_field_name("name")
                            .map(|n| text(n, source))
                            .filter(|n| !n.is_empty())
                            && let Some(ty) = member.child_by_field_name("returns").and_then(|t| {
                                csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                            })
                        {
                            insert_unique(
                                &mut env.method_returns,
                                (owner.clone(), mname.to_owned()),
                                ty,
                            );
                        }
                    }
                    _ => {}
                }
            }
        });
        env
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<CSharpType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self
                .method_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            if let Some(short) = cur.rsplit('.').next()
                && short != cur
                && let Some(entry) = self
                    .method_returns
                    .get(&(short.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            match self.base_classes.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }

    fn lookup_field(&self, owner: &str, field: &str) -> Option<CSharpType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self.member_fields.get(&(cur.to_owned(), field.to_owned())) {
                return entry.clone();
            }
            if let Some(short) = cur.rsplit('.').next()
                && short != cur
                && let Some(entry) = self
                    .member_fields
                    .get(&(short.to_owned(), field.to_owned()))
            {
                return entry.clone();
            }
            match self.base_classes.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }
}

fn csharp_is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "var"
            | "void"
            | "object"
            | "string"
            | "bool"
            | "byte"
            | "sbyte"
            | "short"
            | "ushort"
            | "int"
            | "uint"
            | "long"
            | "ulong"
            | "float"
            | "double"
            | "decimal"
            | "char"
            | "dynamic"
            | "nint"
            | "nuint"
            | "Object"
            | "String"
            | "Boolean"
            | "Int16"
            | "Int32"
            | "Int64"
            | "Single"
            | "Double"
            | "Decimal"
            | "Void"
            | "Task"
            | "ValueTask"
            | "Nullable"
            | "List"
            | "IList"
            | "IEnumerable"
            | "IReadOnlyList"
            | "ICollection"
            | "IReadOnlyCollection"
            | "ISet"
            | "IReadOnlySet"
            | "HashSet"
            | "SortedSet"
            | "Collection"
            | "ObservableCollection"
            | "Queue"
            | "Stack"
            | "LinkedList"
            | "IQueryable"
            | "IOrderedEnumerable"
            | "IOrderedQueryable"
            | "ImmutableList"
            | "ImmutableArray"
            | "ImmutableHashSet"
            | "Span"
            | "ReadOnlySpan"
            | "Memory"
            | "ReadOnlyMemory"
            | "ArraySegment"
            | "IAsyncEnumerable"
            | "Dictionary"
            | "IDictionary"
            | "IReadOnlyDictionary"
            | "Action"
            | "Func"
            | "Type"
            | "Guid"
            | "DateTime"
            | "TimeSpan"
    )
}

fn csharp_is_interface_name(name: &str, interfaces: &HashSet<String>) -> bool {
    let leaf = name.rsplit('.').next().unwrap_or(name);
    if interfaces.contains(name) || interfaces.contains(leaf) {
        return true;
    }
    let mut chars = leaf.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some('I'), Some(c)) if c.is_ascii_uppercase()
    )
}

fn csharp_leaf_type_name<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        match node.kind() {
            "nullable_type" => {
                node = node
                    .child_by_field_name("type")
                    .or_else(|| node.named_child(0))?;
            }
            "generic_name" => node = node.named_child(0)?,
            "qualified_name" | "alias_qualified_name" => {
                node = node.child_by_field_name("name")?;
            }
            "primary_constructor_base_type" => node = node.child_by_field_name("type")?,
            "identifier" => {
                let name = text(node, source);
                return (!name.is_empty()).then_some(name);
            }
            _ => return None,
        }
    }
    None
}

fn csharp_base_from_decl(
    decl: Node<'_>,
    source: &str,
    interfaces: &HashSet<String>,
) -> Option<String> {
    let mut cur = decl.walk();
    let base_list = decl
        .named_children(&mut cur)
        .find(|c| c.kind() == "base_list")?;
    let mut bcur = base_list.walk();
    let first = base_list.named_children(&mut bcur).next()?;
    if first.kind() == "primary_constructor_base_type" {
        let leaf = csharp_leaf_type_name(first, source)?;
        return (!csharp_is_builtin_type(leaf)).then(|| leaf.to_owned());
    }
    let leaf = csharp_leaf_type_name(first, source)?;
    if csharp_is_builtin_type(leaf) || csharp_is_interface_name(leaf, interfaces) {
        return None;
    }
    Some(leaf.to_owned())
}

fn csharp_base_of(from: Node<'_>, ctx: CSharpCtx<'_>) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(parent.kind(), "class_declaration" | "record_declaration") {
            return csharp_base_from_decl(parent, ctx.source, &ctx.env.interfaces);
        }
        if matches!(
            parent.kind(),
            "struct_declaration" | "interface_declaration"
        ) {
            return None;
        }
        node = parent;
    }
    None
}

fn csharp_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<CSharpType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "nullable_type" => {
            let inner_node = node
                .child_by_field_name("type")
                .or_else(|| node.named_child(0))?;
            let inner = csharp_type_from_node(inner_node, source, depth - 1)?;
            Some(match inner {
                CSharpType::Nullable(_) => inner,
                other => CSharpType::Nullable(Box::new(other)),
            })
        }
        "array_type" => {
            let elem = node.child_by_field_name("type")?;
            let inner = csharp_type_from_node(elem, source, depth - 1)?;
            Some(CSharpType::Collection(Box::new(inner)))
        }
        "qualified_name" | "alias_qualified_name" => {
            csharp_type_from_node(node.child_by_field_name("name")?, source, depth - 1)
        }
        "generic_name" => {
            let base = text(node.named_child(0)?, source);
            let mut cur = node.walk();
            let first_arg = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "type_argument_list")
                .and_then(|ta| ta.named_child(0));
            match base {
                "Task" | "ValueTask" => {
                    let inner = csharp_type_from_node(first_arg?, source, depth - 1)?;
                    Some(CSharpType::Task(Box::new(inner)))
                }
                "Nullable" => {
                    let inner = csharp_type_from_node(first_arg?, source, depth - 1)?;
                    Some(CSharpType::Nullable(Box::new(inner)))
                }
                "List"
                | "IList"
                | "IEnumerable"
                | "IReadOnlyList"
                | "ICollection"
                | "IReadOnlyCollection"
                | "ISet"
                | "IReadOnlySet"
                | "HashSet"
                | "SortedSet"
                | "Collection"
                | "ObservableCollection"
                | "Queue"
                | "Stack"
                | "LinkedList"
                | "IQueryable"
                | "IOrderedEnumerable"
                | "IOrderedQueryable"
                | "ImmutableList"
                | "ImmutableArray"
                | "ImmutableHashSet"
                | "Span"
                | "ReadOnlySpan"
                | "Memory"
                | "ReadOnlyMemory"
                | "ArraySegment"
                | "IAsyncEnumerable" => {
                    let inner = csharp_type_from_node(first_arg?, source, depth - 1)?;
                    Some(CSharpType::Collection(Box::new(inner)))
                }
                other => {
                    (!csharp_is_builtin_type(other)).then(|| CSharpType::Named(other.to_owned()))
                }
            }
        }
        "identifier" => {
            let name = text(node, source);
            (!name.is_empty() && !csharp_is_builtin_type(name))
                .then(|| CSharpType::Named(name.to_owned()))
        }
        _ => None,
    }
}

fn csharp_decl_owner_name(decl: Node<'_>, source: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut cur = Some(decl);
    while let Some(node) = cur {
        if matches!(
            node.kind(),
            "class_declaration"
                | "struct_declaration"
                | "record_declaration"
                | "interface_declaration"
        ) && let Some(name) = node.child_by_field_name("name")
        {
            parts.push(text(name, source));
        }
        cur = node.parent();
    }
    if parts.is_empty() {
        return None;
    }
    parts.reverse();
    Some(parts.join("."))
}

fn enclosing_csharp_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "class_declaration"
                | "struct_declaration"
                | "record_declaration"
                | "interface_declaration"
        ) {
            return csharp_decl_owner_name(parent, source);
        }
        node = parent;
    }
    None
}

fn csharp_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "postfix_unary_expression" => {
                let is_null_forgiving = {
                    let mut cur = node.walk();
                    node.children(&mut cur)
                        .any(|c| !c.is_named() && c.kind() == "!")
                };
                if !is_null_forgiving {
                    break;
                }
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn csharp_is_task_builtin_method(method: &str) -> bool {
    matches!(
        method,
        "ConfigureAwait"
            | "Wait"
            | "ContinueWith"
            | "GetAwaiter"
            | "AsTask"
            | "Preserve"
            | "Dispose"
            | "Equals"
            | "GetHashCode"
            | "ToString"
            | "GetType"
    )
}

fn csharp_is_directly_awaited(mut node: Node<'_>) -> bool {
    for _ in 0..4 {
        let Some(parent) = node.parent() else {
            return false;
        };
        match parent.kind() {
            "await_expression" => return true,
            "parenthesized_expression" => node = parent,
            _ => return false,
        }
    }
    false
}

fn csharp_callback_element_type(
    lambda: Node<'_>,
    ctx: CSharpCtx<'_>,
    depth: u8,
) -> Option<CSharpType> {
    if depth == 0 {
        return None;
    }
    let mut arg = lambda;
    while let Some(parent) = arg
        .parent()
        .filter(|p| p.kind() == "parenthesized_expression")
    {
        arg = parent;
    }
    if let Some(parent) = arg.parent().filter(|p| p.kind() == "argument") {
        arg = parent;
    }
    let args = arg.parent().filter(|p| p.kind() == "argument_list")?;
    if args.named_child(0) != Some(arg) {
        return None;
    }
    let call = args.parent().filter(|p| {
        p.kind() == "invocation_expression" && p.child_by_field_name("arguments") == Some(args)
    })?;
    let func = csharp_unwrap_transparent(call.child_by_field_name("function")?);
    let (recv, method) = csharp_call_target_parts(func, ctx.source)?;
    if !matches!(
        method,
        "Select"
            | "SelectMany"
            | "Where"
            | "ForEach"
            | "Any"
            | "All"
            | "Count"
            | "LongCount"
            | "First"
            | "FirstOrDefault"
            | "Last"
            | "LastOrDefault"
            | "Single"
            | "SingleOrDefault"
            | "OrderBy"
            | "OrderByDescending"
            | "ThenBy"
            | "ThenByDescending"
            | "GroupBy"
            | "TakeWhile"
            | "SkipWhile"
            | "Find"
            | "FindAll"
            | "FindIndex"
            | "Exists"
            | "TrueForAll"
            | "RemoveAll"
            | "MinBy"
            | "MaxBy"
            | "DistinctBy"
    ) {
        return None;
    }
    let recv_ty = csharp_expr_type(recv, call, ctx, depth - 1)?;
    match recv_ty.unwrap_nullable() {
        CSharpType::Collection(inner) => Some((**inner).clone()),
        _ => None,
    }
}

fn csharp_call_target_parts<'a>(func: Node<'a>, source: &'a str) -> Option<(Node<'a>, &'a str)> {
    match func.kind() {
        "member_access_expression" => {
            let expr = func.child_by_field_name("expression")?;
            let name_node = func.child_by_field_name("name")?;
            let mname = if name_node.kind() == "generic_name" {
                text(name_node.named_child(0)?, source)
            } else {
                text(name_node, source)
            };
            Some((expr, mname))
        }
        "conditional_access_expression" => {
            let cond = func
                .child_by_field_name("condition")
                .or_else(|| func.named_child(0))?;
            let mut cur = func.walk();
            let binding = func
                .named_children(&mut cur)
                .find(|c| c.kind() == "member_binding_expression")?;
            let name_node = binding.child_by_field_name("name")?;
            let mname = if name_node.kind() == "generic_name" {
                text(name_node.named_child(0)?, source)
            } else {
                text(name_node, source)
            };
            Some((cond, mname))
        }
        _ => None,
    }
}

fn csharp_var_decl_lookup(
    decl: Node<'_>,
    stmt_ctx: Node<'_>,
    name: &str,
    ctx: CSharpCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<CSharpType>> {
    let source = ctx.source;
    let mut cursor = decl.walk();
    for child in decl.named_children(&mut cursor) {
        if child.kind() != "variable_declarator" {
            continue;
        }
        let Some(name_node) = child.child_by_field_name("name") else {
            continue;
        };
        if text(name_node, source) != name {
            continue;
        }
        let ty = decl
            .child_by_field_name("type")
            .and_then(|t| csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
            .or_else(|| {
                let mut vcur = child.walk();
                let init = child.named_children(&mut vcur).find(|c| {
                    *c != name_node
                        && !matches!(c.kind(), "bracketed_argument_list" | "tuple_pattern")
                })?;
                if depth > 0 {
                    csharp_expr_type(init, stmt_ctx, ctx, depth - 1)
                } else {
                    (init.kind() == "object_creation_expression")
                        .then(|| init.child_by_field_name("type"))
                        .flatten()
                        .and_then(|t| csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                }
            });
        return Some(match ty {
            Some(t) => BindingLookup::Typed(t),
            None => BindingLookup::UntypedLocal,
        });
    }
    None
}

fn csharp_pattern_binding_in_condition(
    cond: Node<'_>,
    name: &str,
    source: &str,
    budget: u8,
) -> Option<CSharpType> {
    if budget == 0 {
        return None;
    }
    match cond.kind() {
        "parenthesized_expression" => {
            csharp_pattern_binding_in_condition(cond.named_child(0)?, name, source, budget - 1)
        }
        "binary_expression" => {
            let op = cond.child_by_field_name("operator")?;
            if text(op, source) != "&&" {
                return None;
            }
            csharp_pattern_binding_in_condition(
                cond.child_by_field_name("left")?,
                name,
                source,
                budget - 1,
            )
            .or_else(|| {
                csharp_pattern_binding_in_condition(
                    cond.child_by_field_name("right")?,
                    name,
                    source,
                    budget - 1,
                )
            })
        }
        "is_pattern_expression" => {
            let pat = cond.child_by_field_name("pattern")?;
            if pat.kind() == "declaration_pattern"
                && pat
                    .child_by_field_name("name")
                    .is_some_and(|n| text(n, source) == name)
            {
                return pat
                    .child_by_field_name("type")
                    .and_then(|t| csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
            }
            None
        }
        _ => None,
    }
}

fn csharp_local_fn_return_type(
    from: Node<'_>,
    name: &str,
    source: &str,
) -> Option<Option<CSharpType>> {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if scope.kind() == "block" {
            let mut cur = scope.walk();
            for stmt in scope.named_children(&mut cur) {
                if stmt.kind() == "local_function_statement"
                    && stmt
                        .child_by_field_name("name")
                        .is_some_and(|n| text(n, source) == name)
                {
                    let ret = stmt
                        .child_by_field_name("type")
                        .or_else(|| stmt.child_by_field_name("returns"))
                        .and_then(|t| csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
                    return Some(ret);
                }
            }
        }
        if matches!(
            scope.kind(),
            "method_declaration" | "constructor_declaration" | "class_declaration"
        ) {
            break;
        }
        child = scope;
    }
    None
}

fn csharp_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: CSharpCtx<'_>,
    depth: u8,
) -> BindingLookup<CSharpType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "block" | "switch_section" | "global_statement" => {
                let mut cursor = scope.walk();
                let mut matched: Option<BindingLookup<CSharpType>> = None;
                for stmt in scope.named_children(&mut cursor) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if stmt.kind() == "local_declaration_statement" {
                        let mut scur = stmt.walk();
                        for inner in stmt.named_children(&mut scur) {
                            if inner.kind() == "variable_declaration"
                                && let Some(found) =
                                    csharp_var_decl_lookup(inner, stmt, name, ctx, depth)
                            {
                                matched = Some(found);
                            }
                        }
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "foreach_statement"
                if scope.child_by_field_name("right") != Some(child)
                    && scope
                        .child_by_field_name("left")
                        .is_some_and(|l| l.kind() == "identifier" && text(l, source) == name) =>
            {
                let ty = scope
                    .child_by_field_name("type")
                    .and_then(|t| csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                    .or_else(|| {
                        if depth == 0 {
                            return None;
                        }
                        let right = scope.child_by_field_name("right")?;
                        let rty = csharp_expr_type(right, scope, ctx, depth - 1)?;
                        match rty.unwrap_nullable() {
                            CSharpType::Collection(inner) => Some((**inner).clone()),
                            _ => None,
                        }
                    });
                return match ty {
                    Some(t) => BindingLookup::Typed(t),
                    None => BindingLookup::UntypedLocal,
                };
            }
            "for_statement" | "using_statement"
                if scope.child_by_field_name("body") == Some(child) =>
            {
                let mut cur = scope.walk();
                for part in scope.named_children(&mut cur) {
                    if part.kind() == "variable_declaration"
                        && let Some(found) = csharp_var_decl_lookup(part, scope, name, ctx, depth)
                    {
                        return found;
                    }
                }
            }
            "if_statement" if scope.child_by_field_name("consequence") == Some(child) => {
                if let Some(cond) = scope.child_by_field_name("condition")
                    && let Some(ty) = csharp_pattern_binding_in_condition(cond, name, source, 8)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            "lambda_expression" if scope.child_by_field_name("parameters") != Some(child) => {
                if let Some(params) = scope.child_by_field_name("parameters") {
                    match params.kind() {
                        "implicit_parameter" if text(params, source) == name => {
                            return match csharp_callback_element_type(scope, ctx, depth) {
                                Some(ty) => BindingLookup::Typed(ty),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                        "parameter_list" => {
                            let mut pcur = params.walk();
                            let plist: Vec<Node<'_>> = params
                                .named_children(&mut pcur)
                                .filter(|c| c.kind() == "parameter")
                                .collect();
                            if let Some((idx, param)) = plist.iter().enumerate().find(|(_, p)| {
                                p.child_by_field_name("name")
                                    .is_some_and(|n| text(n, source) == name)
                            }) {
                                let explicit = param.child_by_field_name("type").and_then(|t| {
                                    csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                });
                                let ty = explicit.or_else(|| {
                                    (idx == 0)
                                        .then(|| csharp_callback_element_type(scope, ctx, depth))
                                        .flatten()
                                });
                                return match ty {
                                    Some(t) => BindingLookup::Typed(t),
                                    None => BindingLookup::UntypedLocal,
                                };
                            }
                        }
                        _ => {}
                    }
                }
            }
            "method_declaration" | "constructor_declaration" | "local_function_statement" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                {
                    let mut cursor = params.walk();
                    for param in params.named_children(&mut cursor) {
                        if param.kind() == "parameter"
                            && param
                                .child_by_field_name("name")
                                .is_some_and(|n| text(n, source) == name)
                        {
                            return match param.child_by_field_name("type").and_then(|t| {
                                csharp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                            }) {
                                Some(t) => BindingLookup::Typed(t),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                    }
                }
            }
            "class_declaration"
            | "struct_declaration"
            | "record_declaration"
            | "interface_declaration" => {
                if let Some(owner) = csharp_decl_owner_name(scope, source)
                    && let Some(ty) = ctx.env.lookup_field(&owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn csharp_leftmost_ident<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..16 {
        match node.kind() {
            "identifier" => return Some(text(node, source)),
            "member_access_expression" => node = node.child_by_field_name("expression")?,
            "qualified_name" => node = node.child_by_field_name("qualifier")?,
            "generic_name" => node = node.named_child(0)?,
            _ => return None,
        }
    }
    None
}

fn csharp_expr_type(
    expr: Node<'_>,
    context: Node<'_>,
    ctx: CSharpCtx<'_>,
    depth: u8,
) -> Option<CSharpType> {
    let expr = csharp_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "this" | "this_expression" => enclosing_csharp_type(context, source).map(CSharpType::Named),
        "base" | "base_expression" => csharp_base_of(context, ctx).map(CSharpType::Named),
        "object_creation_expression" => csharp_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "cast_expression" => csharp_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "as_expression" => csharp_type_from_node(
            expr.child_by_field_name("right")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "await_expression" => {
            if depth == 0 {
                return None;
            }
            let inner_expr = expr.named_child(0)?;
            let ty = csharp_expr_type(inner_expr, context, ctx, depth - 1)?;
            Some(match ty {
                CSharpType::Task(inner) => *inner,
                other => other,
            })
        }
        "element_access_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("expression")?;
            let ty = csharp_expr_type(obj, context, ctx, depth - 1)?;
            match ty.unwrap_nullable() {
                CSharpType::Collection(inner) => Some((**inner).clone()),
                _ => None,
            }
        }
        "identifier" => {
            let name = text(expr, source);
            match csharp_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => (is_upper_ident(name) && !csharp_is_builtin_type(name))
                    .then(|| CSharpType::Named(name.to_owned())),
            }
        }
        "member_access_expression" | "conditional_access_expression" => {
            if depth == 0 {
                return None;
            }
            let (inner, prop) = csharp_call_target_parts(expr, source)?;
            let owner_ty = csharp_expr_type(inner, context, ctx, depth - 1)?;
            match owner_ty {
                CSharpType::Nullable(inner_ty) if prop == "Value" => Some(*inner_ty),
                CSharpType::Task(inner_ty) if prop == "Result" => Some(*inner_ty),
                other => {
                    let owner = other.as_named()?;
                    ctx.env.lookup_field(owner, prop)
                }
            }
        }
        "invocation_expression" => {
            if depth == 0 {
                return None;
            }
            let func = csharp_unwrap_transparent(expr.child_by_field_name("function")?);
            match func.kind() {
                "identifier" | "generic_name" => {
                    let fname = if func.kind() == "generic_name" {
                        text(func.named_child(0)?, source)
                    } else {
                        text(func, source)
                    };
                    if let Some(local_ret) = csharp_local_fn_return_type(context, fname, source) {
                        return local_ret;
                    }
                    let mut cur = context;
                    while let Some(parent) = cur.parent() {
                        if matches!(
                            parent.kind(),
                            "class_declaration"
                                | "struct_declaration"
                                | "record_declaration"
                                | "interface_declaration"
                        ) && let Some(owner) = csharp_decl_owner_name(parent, source)
                            && let Some(ret) = ctx.env.lookup_method(&owner, fname)
                        {
                            return Some(ret);
                        }
                        cur = parent;
                    }
                    None
                }
                "member_access_expression" | "conditional_access_expression" => {
                    let (recv, mname) = csharp_call_target_parts(func, source)?;
                    let recv_ty = csharp_expr_type(recv, context, ctx, depth - 1)?;
                    match recv_ty {
                        CSharpType::Nullable(inner) if mname == "GetValueOrDefault" => Some(*inner),
                        CSharpType::Task(inner) => match mname {
                            "ConfigureAwait" | "GetAwaiter" | "AsTask" | "Preserve" => {
                                Some(CSharpType::Task(inner))
                            }
                            "GetResult" => Some(*inner),
                            _ => None,
                        },
                        other => match other.unwrap_nullable() {
                            CSharpType::Collection(inner) => match mname {
                                "Where" | "OrderBy" | "OrderByDescending" | "ThenBy"
                                | "ThenByDescending" | "Distinct" | "DistinctBy" | "Take"
                                | "Skip" | "TakeWhile" | "SkipWhile" | "Reverse" | "ToList"
                                | "ToArray" | "ToHashSet" | "AsEnumerable" | "AsQueryable"
                                | "AsReadOnly" | "Concat" | "Union" | "Intersect" | "Except"
                                | "FindAll" | "GetRange" => {
                                    Some(CSharpType::Collection(inner.clone()))
                                }
                                "First" | "FirstOrDefault" | "Last" | "LastOrDefault"
                                | "Single" | "SingleOrDefault" | "ElementAt"
                                | "ElementAtOrDefault" | "Find" | "FindLast" | "MinBy"
                                | "MaxBy" => Some((**inner).clone()),
                                _ => None,
                            },
                            CSharpType::Named(owner) => ctx.env.lookup_method(owner, mname),
                            _ => None,
                        },
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn csharp_call_receiver_type(name_node: Node<'_>, ctx: CSharpCtx<'_>) -> Option<String> {
    let source = ctx.source;
    let mut node = name_node;
    if node.parent()?.kind() == "generic_name" {
        node = node.parent()?;
    }
    let parent = node.parent()?;
    let (call, expr) = if parent.kind() == "member_access_expression"
        && parent.child_by_field_name("name") == Some(node)
    {
        let inv = parent
            .parent()
            .filter(|n| n.kind() == "invocation_expression")?;
        (inv, parent.child_by_field_name("expression")?)
    } else if parent.kind() == "member_binding_expression"
        && parent.child_by_field_name("name") == Some(node)
    {
        let cond = parent
            .parent()
            .filter(|n| n.kind() == "conditional_access_expression")?;
        let inv = cond
            .parent()
            .filter(|n| n.kind() == "invocation_expression")?;
        let recv = cond
            .child_by_field_name("condition")
            .or_else(|| cond.named_child(0))?;
        (inv, recv)
    } else {
        return None;
    };
    let method_name = text(name_node, source);
    if let Some(ty) = csharp_expr_type(expr, call, ctx, MAX_RECEIVER_DEPTH) {
        let unwrapped = match ty.unwrap_nullable() {
            CSharpType::Task(inner)
                if csharp_is_directly_awaited(call)
                    && !csharp_is_task_builtin_method(method_name) =>
            {
                inner.unwrap_nullable()
            }
            other => other,
        };
        return unwrapped.as_named().map(str::to_owned);
    }
    // Preserve static / namespace-qualified calls (`App.Billing.InvoiceService.Charge(...)`)
    // only when the leftmost identifier is not a local variable or parameter.
    if let Some(root) = csharp_leftmost_ident(expr, source)
        && matches!(
            csharp_binding_type(call, root, ctx, 0),
            BindingLookup::NotBound
        )
    {
        let mut parts = Vec::new();
        csharp_name_parts(expr, source, &mut parts)?;
        return parts
            .last()
            .filter(|last| is_upper_ident(last))
            .map(|_| parts.join("."));
    }
    None
}

// ---------------------------------------------------------------------------
// Kotlin receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum KotlinType {
    Named(String),
    Collection(Box<KotlinType>),
}

impl KotlinType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            Self::Collection(_) => None,
        }
    }
}

#[derive(Default)]
struct KotlinFileEnv {
    fn_returns: HashMap<String, Option<KotlinType>>,
    member_returns: HashMap<(String, String), Option<KotlinType>>,
    member_fields: HashMap<(String, String), Option<KotlinType>>,
    top_level_props: HashMap<String, Option<KotlinType>>,
    superclasses: HashMap<String, Option<String>>,
}

#[derive(Clone, Copy)]
struct KotlinCtx<'a> {
    source: &'a str,
    env: &'a KotlinFileEnv,
}

impl KotlinFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        let mut rcur = root.walk();
        for item in root.named_children(&mut rcur) {
            match item.kind() {
                "function_declaration" => {
                    if let Some(name) = item
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = kotlin_fn_return_type(item, source)
                    {
                        insert_unique(&mut env.fn_returns, name.to_owned(), ret);
                    }
                }
                "property_declaration" => {
                    if let Some((pname, Some(ty))) = kotlin_prop_simple_info(item, source) {
                        insert_unique(&mut env.top_level_props, pname, ty);
                    }
                }
                _ => {}
            }
        }

        walk(root, |node| {
            if !matches!(node.kind(), "class_declaration" | "object_declaration") {
                return;
            }
            let Some(owner) = node
                .child_by_field_name("name")
                .map(|n| text(n, source))
                .filter(|n| !n.is_empty())
            else {
                return;
            };
            if let Some(sup) = kotlin_superclass_from_decl(node, source) {
                insert_unique(&mut env.superclasses, owner.to_owned(), sup);
            }
            let mut ccur = node.walk();
            for child in node.named_children(&mut ccur) {
                match child.kind() {
                    "primary_constructor" => {
                        walk(child, |param| {
                            if param.kind() != "class_parameter" {
                                return;
                            }
                            if let Some((pname, Some(ty))) = kotlin_param_info(param, source) {
                                insert_unique(
                                    &mut env.member_fields,
                                    (owner.to_owned(), pname),
                                    ty,
                                );
                            }
                        });
                    }
                    "class_body" | "enum_class_body" => {
                        env.index_body(owner, child, source);
                    }
                    _ => {}
                }
            }
        });
        env
    }

    fn index_body(&mut self, owner: &str, body: Node<'_>, source: &str) {
        let mut bcur = body.walk();
        for member in body.named_children(&mut bcur) {
            match member.kind() {
                "function_declaration" => {
                    if let Some(mname) = member
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = kotlin_fn_return_type(member, source)
                    {
                        insert_unique(
                            &mut self.member_returns,
                            (owner.to_owned(), mname.to_owned()),
                            ret,
                        );
                    }
                }
                "property_declaration" => {
                    if let Some((pname, Some(ty))) = kotlin_prop_simple_info(member, source) {
                        insert_unique(&mut self.member_fields, (owner.to_owned(), pname), ty);
                    }
                }
                "companion_object" => {
                    let mut ccur = member.walk();
                    if let Some(cbody) = member
                        .named_children(&mut ccur)
                        .find(|c| c.kind() == "class_body")
                    {
                        self.index_body(owner, cbody, source);
                    }
                }
                _ => {}
            }
        }
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<KotlinType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self
                .member_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }

    fn lookup_field(&self, owner: &str, field: &str) -> Option<KotlinType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self.member_fields.get(&(cur.to_owned(), field.to_owned())) {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }
}

fn kotlin_is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "Any"
            | "Unit"
            | "Nothing"
            | "String"
            | "CharSequence"
            | "Boolean"
            | "Byte"
            | "Short"
            | "Int"
            | "Long"
            | "UByte"
            | "UShort"
            | "UInt"
            | "ULong"
            | "Float"
            | "Double"
            | "Char"
            | "Number"
            | "Pair"
            | "Triple"
            | "Map"
            | "MutableMap"
            | "HashMap"
            | "LinkedHashMap"
            | "List"
            | "MutableList"
            | "Set"
            | "MutableSet"
            | "Collection"
            | "MutableCollection"
            | "Iterable"
            | "MutableIterable"
            | "Sequence"
            | "Array"
            | "ArrayList"
            | "LinkedList"
            | "HashSet"
            | "LinkedHashSet"
            | "ArrayDeque"
    )
}

fn kotlin_leaf_user_type<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        match node.kind() {
            "nullable_type" | "parenthesized_type" | "type_projection" => {
                let mut cur = node.walk();
                node = node.named_children(&mut cur).find(|c| {
                    matches!(
                        c.kind(),
                        "user_type" | "nullable_type" | "parenthesized_type" | "type_projection"
                    )
                })?;
            }
            "user_type" => {
                let mut cur = node.walk();
                let leaf = node
                    .named_children(&mut cur)
                    .filter(|c| c.kind() == "identifier")
                    .last()?;
                let name = text(leaf, source);
                return (!name.is_empty()).then_some(name);
            }
            "identifier" => {
                let name = text(node, source);
                return (!name.is_empty()).then_some(name);
            }
            _ => return None,
        }
    }
    None
}

fn kotlin_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<KotlinType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "nullable_type" | "parenthesized_type" | "type_projection" => {
            let mut cur = node.walk();
            let inner = node.named_children(&mut cur).find(|c| {
                matches!(
                    c.kind(),
                    "user_type" | "nullable_type" | "parenthesized_type" | "type_projection"
                )
            })?;
            kotlin_type_from_node(inner, source, depth - 1)
        }
        "user_type" => {
            let base = kotlin_leaf_user_type(node, source)?;
            let mut cur = node.walk();
            let first_arg = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "type_arguments")
                .and_then(|ta| ta.named_child(0));
            match base {
                "List" | "MutableList" | "Set" | "MutableSet" | "Collection"
                | "MutableCollection" | "Iterable" | "MutableIterable" | "Sequence" | "Array"
                | "ArrayList" | "LinkedList" | "HashSet" | "LinkedHashSet" | "ArrayDeque" => {
                    let inner = kotlin_type_from_node(first_arg?, source, depth - 1)?;
                    Some(KotlinType::Collection(Box::new(inner)))
                }
                other => {
                    (!kotlin_is_builtin_type(other)).then(|| KotlinType::Named(other.to_owned()))
                }
            }
        }
        "identifier" => {
            let name = text(node, source);
            (!name.is_empty() && !kotlin_is_builtin_type(name))
                .then(|| KotlinType::Named(name.to_owned()))
        }
        _ => None,
    }
}

fn kotlin_fn_return_type(func: Node<'_>, source: &str) -> Option<KotlinType> {
    let mut cur = func.walk();
    let params = func
        .named_children(&mut cur)
        .find(|c| c.kind() == "function_value_parameters")?;
    let mut rcur = func.walk();
    let ty_node = func.named_children(&mut rcur).find(|c| {
        c.start_byte() >= params.end_byte()
            && matches!(
                c.kind(),
                "user_type" | "nullable_type" | "parenthesized_type"
            )
    })?;
    kotlin_type_from_node(ty_node, source, MAX_TYPE_UNWRAP_DEPTH)
}

fn kotlin_param_info(param: Node<'_>, source: &str) -> Option<(String, Option<KotlinType>)> {
    let mut cur = param.walk();
    let mut ident = None;
    let mut ty_node = None;
    for ch in param.named_children(&mut cur) {
        if ident.is_none() && ch.kind() == "identifier" {
            ident = Some(ch);
        } else if matches!(
            ch.kind(),
            "user_type" | "nullable_type" | "parenthesized_type"
        ) {
            ty_node = Some(ch);
        }
    }
    let name = text(ident?, source);
    if name.is_empty() {
        return None;
    }
    let ty = ty_node.and_then(|t| kotlin_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
    Some((name.to_owned(), ty))
}

fn kotlin_prop_parts<'a>(prop: Node<'a>) -> Option<(Node<'a>, Option<Node<'a>>, Option<Node<'a>>)> {
    let mut pcur = prop.walk();
    let var_decl = prop
        .named_children(&mut pcur)
        .find(|c| c.kind() == "variable_declaration")?;
    let mut vcur = var_decl.walk();
    let mut ident = None;
    let mut ty_node = None;
    for child in var_decl.named_children(&mut vcur) {
        if ident.is_none() && child.kind() == "identifier" {
            ident = Some(child);
        } else if matches!(
            child.kind(),
            "user_type" | "nullable_type" | "parenthesized_type"
        ) {
            ty_node = Some(child);
        }
    }
    let ident = ident?;
    let mut ecur = prop.walk();
    let init = prop.named_children(&mut ecur).find(|c| {
        c.start_byte() >= var_decl.end_byte()
            && !matches!(
                c.kind(),
                "getter"
                    | "setter"
                    | "property_delegate"
                    | "type_constraints"
                    | "modifiers"
                    | "variable_declaration"
                    | "multi_variable_declaration"
            )
    });
    Some((ident, ty_node, init))
}

fn kotlin_simple_value_type(value: Node<'_>, source: &str) -> Option<KotlinType> {
    let value = kotlin_unwrap_transparent(value);
    match value.kind() {
        "call_expression" => kotlin_ctor_call_type(value, source),
        "as_expression" => kotlin_type_from_node(
            value.child_by_field_name("right")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        _ => None,
    }
}

fn kotlin_prop_simple_info(prop: Node<'_>, source: &str) -> Option<(String, Option<KotlinType>)> {
    let (ident, ty_node, init) = kotlin_prop_parts(prop)?;
    let name = text(ident, source);
    if name.is_empty() {
        return None;
    }
    let ty = ty_node
        .and_then(|t| kotlin_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
        .or_else(|| init.and_then(|v| kotlin_simple_value_type(v, source)));
    Some((name.to_owned(), ty))
}

fn kotlin_superclass_from_decl(decl: Node<'_>, source: &str) -> Option<String> {
    let mut cur = decl.walk();
    let specs = decl
        .named_children(&mut cur)
        .find(|c| c.kind() == "delegation_specifiers")?;
    let mut scur = specs.walk();
    let items: Vec<Node<'_>> = specs
        .named_children(&mut scur)
        .filter(|c| c.kind() == "delegation_specifier")
        .collect();
    let mut ctor_bases = Vec::new();
    let mut bare_types = Vec::new();
    for item in &items {
        let mut icur = item.walk();
        for ch in item.named_children(&mut icur) {
            match ch.kind() {
                "constructor_invocation" => {
                    let mut ucur = ch.walk();
                    if let Some(ut) = ch
                        .named_children(&mut ucur)
                        .find(|c| c.kind() == "user_type")
                        && let Some(leaf) = kotlin_leaf_user_type(ut, source)
                        && !kotlin_is_builtin_type(leaf)
                    {
                        ctor_bases.push(leaf.to_owned());
                    }
                }
                "user_type" => {
                    if let Some(leaf) = kotlin_leaf_user_type(ch, source)
                        && !kotlin_is_builtin_type(leaf)
                    {
                        bare_types.push(leaf.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    if ctor_bases.len() == 1 {
        return ctor_bases.into_iter().next();
    }
    if ctor_bases.is_empty() && items.len() == 1 && bare_types.len() == 1 {
        return bare_types.into_iter().next();
    }
    None
}

fn kotlin_superclass_of(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(parent.kind(), "class_declaration" | "object_declaration") {
            return kotlin_superclass_from_decl(parent, source);
        }
        node = parent;
    }
    None
}

fn kotlin_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "unary_expression" => {
                let is_non_null = {
                    let mut cur = node.walk();
                    node.children(&mut cur)
                        .any(|c| !c.is_named() && c.kind() == "!!")
                };
                if !is_non_null {
                    break;
                }
                let Some(inner) = node
                    .child_by_field_name("argument")
                    .or_else(|| node.named_child(0))
                else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn kotlin_ctor_call_type(node: Node<'_>, source: &str) -> Option<KotlinType> {
    if node.kind() != "call_expression" {
        return None;
    }
    let callee = node.named_child(0)?;
    match callee.kind() {
        "identifier" => {
            let name = text(callee, source);
            if matches!(
                name,
                "listOf"
                    | "mutableListOf"
                    | "arrayListOf"
                    | "setOf"
                    | "mutableSetOf"
                    | "hashSetOf"
                    | "linkedSetOf"
                    | "arrayOf"
                    | "sequenceOf"
                    | "emptyList"
                    | "emptySet"
            ) {
                let mut cur = node.walk();
                let arg = node
                    .named_children(&mut cur)
                    .find(|c| c.kind() == "type_arguments")
                    .and_then(|ta| ta.named_child(0))?;
                let inner = kotlin_type_from_node(arg, source, MAX_TYPE_UNWRAP_DEPTH)?;
                return Some(KotlinType::Collection(Box::new(inner)));
            }
            (is_upper_ident(name) && !kotlin_is_builtin_type(name))
                .then(|| KotlinType::Named(name.to_owned()))
        }
        "navigation_expression" => {
            let mut cur = callee.walk();
            let last = callee.named_children(&mut cur).last()?;
            let name = text(last, source);
            (is_upper_ident(name) && !kotlin_is_builtin_type(name))
                .then(|| KotlinType::Named(name.to_owned()))
        }
        _ => None,
    }
}

fn enclosing_kotlin_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(parent.kind(), "class_declaration" | "object_declaration") {
            return parent
                .child_by_field_name("name")
                .map(|n| text(n, source).to_owned());
        }
        node = parent;
    }
    None
}

fn kotlin_enclosing_lambda_call<'a>(
    lambda: Node<'a>,
    source: &'a str,
) -> Option<(Node<'a>, Node<'a>, &'a str)> {
    let mut arg = lambda;
    if let Some(parent) = arg.parent().filter(|p| p.kind() == "annotated_lambda") {
        arg = parent;
    } else if let Some(va) = arg.parent().filter(|p| p.kind() == "value_argument") {
        let vargs = va.parent().filter(|p| p.kind() == "value_arguments")?;
        if vargs.named_child(0) != Some(va) {
            return None;
        }
        arg = vargs;
    }
    let call = arg.parent().filter(|p| p.kind() == "call_expression")?;
    let callee = kotlin_unwrap_transparent(call.named_child(0)?);
    if callee.kind() != "navigation_expression" {
        return None;
    }
    let mut cur = callee.walk();
    let children: Vec<Node<'a>> = callee.named_children(&mut cur).collect();
    if children.len() < 2 {
        return None;
    }
    let method = text(*children.last()?, source);
    Some((call, callee, method))
}

fn kotlin_lambda_param_type(lambda: Node<'_>, ctx: KotlinCtx<'_>, depth: u8) -> Option<KotlinType> {
    if depth == 0 {
        return None;
    }
    let (call, callee, method) = kotlin_enclosing_lambda_call(lambda, ctx.source)?;
    let recv_ty = kotlin_nav_receiver_type(callee, call, ctx, depth - 1)?;
    if matches!(method, "let" | "also" | "takeIf" | "takeUnless") {
        return Some(recv_ty);
    }
    if matches!(
        method,
        "map"
            | "mapNotNull"
            | "flatMap"
            | "flatMapIterable"
            | "filter"
            | "filterNot"
            | "forEach"
            | "onEach"
            | "find"
            | "findLast"
            | "first"
            | "firstOrNull"
            | "last"
            | "lastOrNull"
            | "single"
            | "singleOrNull"
            | "any"
            | "all"
            | "none"
            | "count"
            | "associateBy"
            | "groupBy"
            | "sortedBy"
            | "sortedByDescending"
            | "minBy"
            | "minByOrNull"
            | "maxBy"
            | "maxByOrNull"
            | "takeWhile"
            | "dropWhile"
            | "partition"
    ) && let KotlinType::Collection(inner) = recv_ty
    {
        return Some(*inner);
    }
    None
}

fn kotlin_this_type(from: Node<'_>, ctx: KotlinCtx<'_>, depth: u8) -> Option<KotlinType> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "lambda_literal" {
            if depth > 0
                && let Some((call, callee, method)) =
                    kotlin_enclosing_lambda_call(parent, ctx.source)
                && matches!(method, "apply" | "run")
            {
                return kotlin_nav_receiver_type(callee, call, ctx, depth - 1);
            }
        } else if matches!(parent.kind(), "class_declaration" | "object_declaration") {
            return parent
                .child_by_field_name("name")
                .map(|n| KotlinType::Named(text(n, ctx.source).to_owned()));
        }
        node = parent;
    }
    None
}

fn kotlin_prop_decl_lookup(
    prop: Node<'_>,
    name: &str,
    ctx: KotlinCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<KotlinType>> {
    let (ident, ty_node, init) = kotlin_prop_parts(prop)?;
    if text(ident, ctx.source) != name {
        return None;
    }
    let ty = ty_node
        .and_then(|t| kotlin_type_from_node(t, ctx.source, MAX_TYPE_UNWRAP_DEPTH))
        .or_else(|| {
            let val = init?;
            if depth > 0 {
                kotlin_expr_type(val, prop, ctx, depth - 1)
            } else {
                kotlin_simple_value_type(val, ctx.source)
            }
        });
    Some(match ty {
        Some(t) => BindingLookup::Typed(t),
        None => BindingLookup::UntypedLocal,
    })
}

fn kotlin_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: KotlinCtx<'_>,
    depth: u8,
) -> BindingLookup<KotlinType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "block" | "statements" | "function_body" | "source_file" => {
                let mut cursor = scope.walk();
                let mut matched: Option<BindingLookup<KotlinType>> = None;
                for stmt in scope.named_children(&mut cursor) {
                    if scope.kind() != "source_file" && stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if stmt.kind() == "property_declaration"
                        && let Some(res) = kotlin_prop_decl_lookup(stmt, name, ctx, depth)
                    {
                        matched = Some(res);
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "for_statement" => {
                let mut fcur = scope.walk();
                let children: Vec<Node<'_>> = scope
                    .named_children(&mut fcur)
                    .filter(|c| !matches!(c.kind(), "annotation" | "label"))
                    .collect();
                if children.len() >= 3
                    && children.last() == Some(&child)
                    && children[0].kind() == "variable_declaration"
                    && let Some((vname, explicit_ty)) = kotlin_param_info(children[0], source)
                    && vname == name
                {
                    let ty = explicit_ty.or_else(|| {
                        if depth == 0 {
                            return None;
                        }
                        let coll = children[children.len() - 2];
                        match kotlin_expr_type(coll, scope, ctx, depth - 1)? {
                            KotlinType::Collection(inner) => Some(*inner),
                            _ => None,
                        }
                    });
                    return match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
            }
            "lambda_literal" => {
                // Preceding property declarations inside the lambda body.
                let mut lcur = scope.walk();
                let mut matched: Option<BindingLookup<KotlinType>> = None;
                let mut lambda_params = None;
                for stmt in scope.named_children(&mut lcur) {
                    if stmt.kind() == "lambda_parameters" {
                        lambda_params = Some(stmt);
                        continue;
                    }
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if stmt.kind() == "property_declaration"
                        && let Some(res) = kotlin_prop_decl_lookup(stmt, name, ctx, depth)
                    {
                        matched = Some(res);
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
                if let Some(lparams) = lambda_params {
                    if lparams != child {
                        let mut pcur = lparams.walk();
                        let decls: Vec<Node<'_>> = lparams
                            .named_children(&mut pcur)
                            .filter(|c| c.kind() == "variable_declaration")
                            .collect();
                        if let Some((idx, vd)) = decls.iter().enumerate().find(|(_, vd)| {
                            kotlin_param_info(**vd, source).is_some_and(|(pname, _)| pname == name)
                        }) {
                            let explicit = kotlin_param_info(*vd, source).and_then(|(_, ty)| ty);
                            let ty = explicit.or_else(|| {
                                (idx == 0 && decls.len() == 1)
                                    .then(|| kotlin_lambda_param_type(scope, ctx, depth))
                                    .flatten()
                            });
                            return match ty {
                                Some(t) => BindingLookup::Typed(t),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                    }
                } else if name == "it" {
                    return match kotlin_lambda_param_type(scope, ctx, depth) {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
            }
            "function_declaration" => {
                let mut fcur = scope.walk();
                for ch in scope.named_children(&mut fcur) {
                    if ch.kind() == "function_value_parameters" && ch != child {
                        let mut pcur = ch.walk();
                        for param in ch.named_children(&mut pcur) {
                            if param.kind() == "parameter"
                                && let Some((pname, ty)) = kotlin_param_info(param, source)
                                && pname == name
                            {
                                return match ty {
                                    Some(t) => BindingLookup::Typed(t),
                                    None => BindingLookup::UntypedLocal,
                                };
                            }
                        }
                    }
                }
            }
            "class_declaration" | "object_declaration" => {
                if let Some(owner) = scope
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    && let Some(ty) = ctx.env.lookup_field(owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn kotlin_nav_receiver_type(
    nav: Node<'_>,
    context: Node<'_>,
    ctx: KotlinCtx<'_>,
    depth: u8,
) -> Option<KotlinType> {
    let mut cur = nav.walk();
    let children: Vec<Node<'_>> = nav.named_children(&mut cur).collect();
    if children.len() < 2 {
        return None;
    }
    let mut ty = kotlin_expr_type(children[0], context, ctx, depth)?;
    for &seg in &children[1..children.len() - 1] {
        let field = text(seg, ctx.source);
        let owner = ty.as_named()?;
        ty = ctx.env.lookup_field(owner, field)?;
    }
    Some(ty)
}

fn kotlin_expr_type(
    expr: Node<'_>,
    context: Node<'_>,
    ctx: KotlinCtx<'_>,
    depth: u8,
) -> Option<KotlinType> {
    let expr = kotlin_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "this_expression" => kotlin_this_type(context, ctx, depth),
        "super_expression" => {
            let mut cur = expr.walk();
            if let Some(ut) = expr
                .named_children(&mut cur)
                .find(|c| c.kind() == "user_type")
            {
                return kotlin_type_from_node(ut, source, MAX_TYPE_UNWRAP_DEPTH);
            }
            kotlin_superclass_of(context, source).map(KotlinType::Named)
        }
        "as_expression" => kotlin_type_from_node(
            expr.child_by_field_name("right")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "identifier" => {
            let obj_name = text(expr, source);
            match kotlin_binding_type(context, obj_name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => ctx
                    .env
                    .top_level_props
                    .get(obj_name)
                    .and_then(|o| o.clone())
                    .or_else(|| {
                        (is_upper_ident(obj_name) && !kotlin_is_builtin_type(obj_name))
                            .then(|| KotlinType::Named(obj_name.to_owned()))
                    }),
            }
        }
        "navigation_expression" => {
            if depth == 0 {
                return None;
            }
            let mut cur = expr.walk();
            let children: Vec<Node<'_>> = expr.named_children(&mut cur).collect();
            if children.len() < 2 {
                return None;
            }
            let mut ty = kotlin_expr_type(children[0], context, ctx, depth - 1)?;
            for &seg in &children[1..] {
                let field = text(seg, source);
                let owner = ty.as_named()?;
                ty = ctx.env.lookup_field(owner, field)?;
            }
            Some(ty)
        }
        "call_expression" => {
            if depth == 0 {
                return None;
            }
            let callee = kotlin_unwrap_transparent(expr.named_child(0)?);
            match callee.kind() {
                "identifier" => {
                    let fname = text(callee, source);
                    if let Some(coll) = kotlin_ctor_call_type(expr, source)
                        && matches!(coll, KotlinType::Collection(_))
                    {
                        return Some(coll);
                    }
                    // Same-class / enclosing-class method first.
                    if let Some(owner) = enclosing_kotlin_type(context, source)
                        && let Some(ret) = ctx.env.lookup_method(&owner, fname)
                    {
                        return Some(ret);
                    }
                    // Top-level function return type (when not shadowed by a local).
                    if matches!(
                        kotlin_binding_type(context, fname, ctx, 0),
                        BindingLookup::NotBound
                    ) {
                        if let Some(ret) = ctx.env.fn_returns.get(fname).and_then(|o| o.clone()) {
                            return Some(ret);
                        }
                        if is_upper_ident(fname) && !kotlin_is_builtin_type(fname) {
                            return Some(KotlinType::Named(fname.to_owned()));
                        }
                    }
                    None
                }
                "navigation_expression" => {
                    let mut cur = callee.walk();
                    let children: Vec<Node<'_>> = callee.named_children(&mut cur).collect();
                    if children.len() < 2 {
                        return None;
                    }
                    let method = text(*children.last()?, source);
                    if let Some(recv_ty) = kotlin_nav_receiver_type(callee, context, ctx, depth - 1)
                    {
                        if matches!(method, "also" | "apply" | "takeIf" | "takeUnless") {
                            return Some(recv_ty);
                        }
                        match recv_ty {
                            KotlinType::Collection(inner) => match method {
                                "filter" | "filterNot" | "filterNotNull" | "onEach" | "sorted"
                                | "sortedBy" | "sortedByDescending" | "reversed" | "distinct"
                                | "distinctBy" | "take" | "drop" | "takeWhile" | "dropWhile"
                                | "asSequence" | "toList" | "toMutableList" | "toSet"
                                | "toMutableSet" | "subList" => Some(KotlinType::Collection(inner)),
                                "first" | "firstOrNull" | "last" | "lastOrNull" | "single"
                                | "singleOrNull" | "find" | "findLast" | "get" | "elementAt"
                                | "elementAtOrNull" | "random" | "randomOrNull" => Some(*inner),
                                _ => None,
                            },
                            KotlinType::Named(owner) => {
                                ctx.env.lookup_method(&owner, method).or_else(|| {
                                    (is_upper_ident(method) && !kotlin_is_builtin_type(method))
                                        .then(|| KotlinType::Named(method.to_owned()))
                                })
                            }
                        }
                    } else {
                        (is_upper_ident(method) && !kotlin_is_builtin_type(method))
                            .then(|| KotlinType::Named(method.to_owned()))
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn kotlin_receiver_type(name_node: Node<'_>, ctx: KotlinCtx<'_>) -> Option<String> {
    let nav = name_node
        .parent()
        .filter(|n| n.kind() == "navigation_expression")?;
    let call = nav
        .parent()
        .filter(|n| n.kind() == "call_expression" && n.named_child(0) == Some(nav))?;
    let mut cur = nav.walk();
    let children: Vec<Node<'_>> = nav.named_children(&mut cur).collect();
    if children.len() < 2 || children.last() != Some(&name_node) {
        return None;
    }
    kotlin_nav_receiver_type(nav, call, ctx, MAX_RECEIVER_DEPTH)?
        .as_named()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Swift receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum SwiftType {
    Named(String),
    Collection(Box<SwiftType>),
}

impl SwiftType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            Self::Collection(_) => None,
        }
    }
}

#[derive(Default)]
struct SwiftFileEnv {
    fn_returns: HashMap<String, Option<SwiftType>>,
    member_returns: HashMap<(String, String), Option<SwiftType>>,
    member_fields: HashMap<(String, String), Option<SwiftType>>,
    top_level_props: HashMap<String, Option<SwiftType>>,
    superclasses: HashMap<String, Option<String>>,
    protocols: HashSet<String>,
}

#[derive(Clone, Copy)]
struct SwiftCtx<'a> {
    source: &'a str,
    env: &'a SwiftFileEnv,
}

impl SwiftFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        walk(root, |node| {
            if node.kind() == "protocol_declaration"
                && let Some(name) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
            {
                env.protocols.insert(name.to_owned());
            }
        });
        let mut rcur = root.walk();
        for item in root.named_children(&mut rcur) {
            match item.kind() {
                "function_declaration" => {
                    if let Some(name) = item
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = item
                            .child_by_field_name("return_type")
                            .and_then(|t| swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                    {
                        insert_unique(&mut env.fn_returns, name.to_owned(), ret);
                    }
                }
                "property_declaration" => {
                    if let Some((pname, Some(ty))) = swift_prop_simple_info(item, source) {
                        insert_unique(&mut env.top_level_props, pname, ty);
                    }
                }
                _ => {}
            }
        }
        walk(root, |node| match node.kind() {
            "class_declaration" => {
                let Some(owner) = swift_decl_owner_name(node, source) else {
                    return;
                };
                if node
                    .child_by_field_name("declaration_kind")
                    .is_some_and(|k| text(k, source) == "class")
                    && let Some(sup) = swift_superclass_from_decl(node, source, &env.protocols)
                {
                    insert_unique(&mut env.superclasses, owner.clone(), sup);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    env.index_body(&owner, body, source);
                }
            }
            "protocol_declaration" => {
                let Some(owner) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                if let Some(body) = node.child_by_field_name("body") {
                    env.index_body(owner, body, source);
                }
            }
            _ => {}
        });
        env
    }

    fn index_body(&mut self, owner: &str, body: Node<'_>, source: &str) {
        let mut cur = body.walk();
        for member in body.named_children(&mut cur) {
            match member.kind() {
                "property_declaration" => {
                    if let Some((pname, Some(ty))) = swift_prop_simple_info(member, source) {
                        insert_unique(&mut self.member_fields, (owner.to_owned(), pname), ty);
                    }
                }
                "function_declaration" | "protocol_function_declaration" => {
                    if let Some(mname) = member
                        .child_by_field_name("name")
                        .map(|n| text(n, source))
                        .filter(|n| !n.is_empty())
                        && let Some(ret) = member
                            .child_by_field_name("return_type")
                            .and_then(|t| swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                    {
                        insert_unique(
                            &mut self.member_returns,
                            (owner.to_owned(), mname.to_owned()),
                            ret,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<SwiftType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self
                .member_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }

    fn lookup_field(&self, owner: &str, field: &str) -> Option<SwiftType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self.member_fields.get(&(cur.to_owned(), field.to_owned())) {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }
}

fn swift_is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "Any"
            | "AnyObject"
            | "Void"
            | "Never"
            | "Self"
            | "String"
            | "Substring"
            | "Character"
            | "Bool"
            | "Int"
            | "Int8"
            | "Int16"
            | "Int32"
            | "Int64"
            | "UInt"
            | "UInt8"
            | "UInt16"
            | "UInt32"
            | "UInt64"
            | "Float"
            | "Double"
            | "Optional"
            | "Array"
            | "Set"
            | "Dictionary"
            | "ArraySlice"
            | "ContiguousArray"
            | "AnySequence"
            | "AnyCollection"
            | "OrderedSet"
    )
}

fn swift_is_stdlib_protocol(name: &str) -> bool {
    matches!(
        name,
        "Equatable"
            | "Hashable"
            | "Comparable"
            | "Codable"
            | "Encodable"
            | "Decodable"
            | "Error"
            | "LocalizedError"
            | "Sendable"
            | "Identifiable"
            | "ObservableObject"
            | "CustomStringConvertible"
            | "CustomDebugStringConvertible"
            | "CaseIterable"
            | "RawRepresentable"
            | "Sequence"
            | "Collection"
            | "IteratorProtocol"
            | "View"
            | "AnyObject"
            | "Actor"
    )
}

fn swift_leaf_type_name<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        match node.kind() {
            "type_annotation" => node = node.named_child(0)?,
            "optional_type" => {
                node = node
                    .child_by_field_name("wrapped")
                    .or_else(|| node.named_child(0))?;
            }
            "user_type" => {
                let mut cur = node.walk();
                let last = node
                    .named_children(&mut cur)
                    .filter(|c| c.kind() == "type_identifier")
                    .last()?;
                let name = text(last, source);
                return (!name.is_empty()).then_some(name);
            }
            "type_identifier" => {
                let name = text(node, source);
                return (!name.is_empty()).then_some(name);
            }
            _ => return None,
        }
    }
    None
}

fn swift_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<SwiftType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "type_annotation" => swift_type_from_node(node.named_child(0)?, source, depth - 1),
        "optional_type" => {
            let inner = node
                .child_by_field_name("wrapped")
                .or_else(|| node.named_child(0))?;
            swift_type_from_node(inner, source, depth - 1)
        }
        "array_type" => {
            let elem = node
                .child_by_field_name("element")
                .or_else(|| node.named_child(0))?;
            let inner = swift_type_from_node(elem, source, depth - 1)?;
            Some(SwiftType::Collection(Box::new(inner)))
        }
        "user_type" => {
            let base = swift_leaf_type_name(node, source)?;
            let mut cur = node.walk();
            let first_arg = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "type_arguments")
                .and_then(|ta| ta.named_child(0));
            match base {
                "Optional" => swift_type_from_node(first_arg?, source, depth - 1),
                "Array" | "Set" | "ArraySlice" | "ContiguousArray" | "AnySequence"
                | "AnyCollection" | "OrderedSet" => {
                    let inner = swift_type_from_node(first_arg?, source, depth - 1)?;
                    Some(SwiftType::Collection(Box::new(inner)))
                }
                other => {
                    (!swift_is_builtin_type(other)).then(|| SwiftType::Named(other.to_owned()))
                }
            }
        }
        "type_identifier" => {
            let name = text(node, source);
            (!name.is_empty() && !swift_is_builtin_type(name))
                .then(|| SwiftType::Named(name.to_owned()))
        }
        _ => None,
    }
}

fn swift_decl_owner_name(decl: Node<'_>, source: &str) -> Option<String> {
    let name_node = decl.child_by_field_name("name")?;
    swift_leaf_type_name(name_node, source).map(str::to_owned)
}

fn swift_superclass_from_decl(
    decl: Node<'_>,
    source: &str,
    protocols: &HashSet<String>,
) -> Option<String> {
    let mut cur = decl.walk();
    let first = decl
        .named_children(&mut cur)
        .find(|c| c.kind() == "inheritance_specifier")?;
    let inh = first
        .child_by_field_name("inherits_from")
        .or_else(|| first.named_child(0))?;
    let leaf = swift_leaf_type_name(inh, source)?;
    if swift_is_builtin_type(leaf) || swift_is_stdlib_protocol(leaf) || protocols.contains(leaf) {
        return None;
    }
    Some(leaf.to_owned())
}

fn swift_superclass_of(from: Node<'_>, ctx: SwiftCtx<'_>) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "class_declaration" {
            if parent
                .child_by_field_name("declaration_kind")
                .is_some_and(|k| text(k, ctx.source) == "class")
            {
                return swift_superclass_from_decl(parent, ctx.source, &ctx.env.protocols);
            }
            if let Some(owner) = swift_decl_owner_name(parent, ctx.source) {
                return ctx.env.superclasses.get(&owner).and_then(|o| o.clone());
            }
            return None;
        }
        node = parent;
    }
    None
}

fn enclosing_swift_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "class_declaration" {
            return swift_decl_owner_name(parent, source);
        }
        node = parent;
    }
    None
}

fn swift_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "tuple_expression" if node.named_child_count() == 1 => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "try_expression" | "await_expression" => {
                let Some(inner) = node.child_by_field_name("expr").or_else(|| {
                    let mut cur = node.walk();
                    node.named_children(&mut cur)
                        .find(|c| c.kind() != "try_operator")
                }) else {
                    break;
                };
                node = inner;
            }
            "postfix_expression"
                if node
                    .child_by_field_name("operation")
                    .is_some_and(|op| op.kind() == "bang") =>
            {
                let Some(inner) = node
                    .child_by_field_name("target")
                    .or_else(|| node.named_child(0))
                else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn swift_as_target_type<'a>(node: Node<'a>) -> Option<Node<'a>> {
    node.child_by_field_name("type").or_else(|| {
        let mut cur = node.walk();
        node.named_children(&mut cur)
            .filter(|c| c.kind() != "as_operator")
            .last()
    })
}

fn swift_simple_value_type(value: Node<'_>, source: &str) -> Option<SwiftType> {
    let value = swift_unwrap_transparent(value);
    match value.kind() {
        "call_expression" => swift_ctor_call_type(value, source),
        "as_expression" => {
            swift_type_from_node(swift_as_target_type(value)?, source, MAX_TYPE_UNWRAP_DEPTH)
        }
        _ => None,
    }
}

fn swift_ctor_call_type(node: Node<'_>, source: &str) -> Option<SwiftType> {
    if node.kind() != "call_expression" {
        return None;
    }
    let callee = swift_unwrap_transparent(node.named_child(0)?);
    match callee.kind() {
        "simple_identifier" => {
            let name = text(callee, source);
            (is_upper_ident(name) && !swift_is_builtin_type(name))
                .then(|| SwiftType::Named(name.to_owned()))
        }
        "user_type" => swift_type_from_node(callee, source, MAX_TYPE_UNWRAP_DEPTH),
        _ => None,
    }
}

fn swift_prop_simple_info(prop: Node<'_>, source: &str) -> Option<(String, Option<SwiftType>)> {
    let pat = prop.child_by_field_name("name")?;
    let bound = pat
        .child_by_field_name("bound_identifier")
        .or_else(|| (pat.kind() == "simple_identifier").then_some(pat))?;
    let name = text(bound, source);
    if name.is_empty() {
        return None;
    }
    let mut pcur = prop.walk();
    let ty = prop
        .named_children(&mut pcur)
        .find(|c| c.kind() == "type_annotation")
        .and_then(|t| swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
        .or_else(|| {
            prop.child_by_field_name("value")
                .and_then(|v| swift_simple_value_type(v, source))
        });
    Some((name.to_owned(), ty))
}

fn swift_prop_decl_lookup(
    prop: Node<'_>,
    name: &str,
    ctx: SwiftCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<SwiftType>> {
    let pat = prop.child_by_field_name("name")?;
    let bound = pat
        .child_by_field_name("bound_identifier")
        .or_else(|| (pat.kind() == "simple_identifier").then_some(pat))?;
    if text(bound, ctx.source) != name {
        return None;
    }
    let mut pcur = prop.walk();
    let ty = prop
        .named_children(&mut pcur)
        .find(|c| c.kind() == "type_annotation")
        .and_then(|t| swift_type_from_node(t, ctx.source, MAX_TYPE_UNWRAP_DEPTH))
        .or_else(|| {
            let val = prop.child_by_field_name("value")?;
            if depth > 0 {
                swift_expr_type(val, prop, ctx, depth - 1)
            } else {
                swift_simple_value_type(val, ctx.source)
            }
        });
    Some(match ty {
        Some(t) => BindingLookup::Typed(t),
        None => BindingLookup::UntypedLocal,
    })
}

/// Extracts `(bound_ident, optional_type_annotation, optional_init_expr)` clauses
/// from a Swift `if_statement` or `guard_statement` (handles `if let s = opt`,
/// shorthand `if let opt`, and multi-clause `if let s = opt, let r = s.repo`).
fn swift_binding_clauses<'a>(
    stmt: Node<'a>,
) -> Vec<(Node<'a>, Option<Node<'a>>, Option<Node<'a>>)> {
    let mut clauses = Vec::new();
    let count = stmt.child_count();
    let mut i = 0usize;
    while i < count {
        let Some(ch) = stmt.child(i as u32) else {
            break;
        };
        if matches!(ch.kind(), "statements" | "else" | "if_statement") {
            break;
        }
        if ch.kind() == "value_binding_pattern" {
            let mut j = i + 1;
            let mut ident = None;
            let mut ty_ann = None;
            let mut init = None;
            while j < count {
                let Some(next) = stmt.child(j as u32) else {
                    break;
                };
                if matches!(
                    next.kind(),
                    "statements" | "else" | "if_statement" | "value_binding_pattern" | ","
                ) {
                    break;
                }
                if ident.is_none()
                    && (stmt.field_name_for_child(j as u32) == Some("bound_identifier")
                        || next.kind() == "simple_identifier")
                {
                    ident = Some(next);
                } else if ident.is_none() && next.kind() == "pattern" {
                    ident = next.child_by_field_name("bound_identifier");
                } else if next.kind() == "type_annotation" && ty_ann.is_none() {
                    ty_ann = Some(next);
                } else if !next.is_named() && next.kind() == "=" {
                    // Take the first named expression child after `=`.
                    let mut k = j + 1;
                    while k < count {
                        let Some(rhs) = stmt.child(k as u32) else {
                            break;
                        };
                        if matches!(
                            rhs.kind(),
                            "statements" | "else" | "if_statement" | "value_binding_pattern" | ","
                        ) {
                            break;
                        }
                        if rhs.is_named() {
                            init = Some(rhs);
                            j = k;
                            break;
                        }
                        k += 1;
                    }
                    break;
                }
                j += 1;
            }
            if let Some(id) = ident {
                clauses.push((id, ty_ann, init));
            }
            i = j;
            continue;
        }
        i += 1;
    }
    clauses
}

fn swift_callback_element_type(
    lambda: Node<'_>,
    ctx: SwiftCtx<'_>,
    depth: u8,
) -> Option<SwiftType> {
    if depth == 0 {
        return None;
    }
    let mut arg = lambda;
    if let Some(va) = arg.parent().filter(|p| p.kind() == "value_argument") {
        let vargs = va.parent().filter(|p| p.kind() == "value_arguments")?;
        if vargs.named_child(0) != Some(va) {
            return None;
        }
        arg = vargs;
    }
    let suffix = arg.parent().filter(|p| p.kind() == "call_suffix")?;
    let call = suffix.parent().filter(|p| p.kind() == "call_expression")?;
    let callee = swift_unwrap_transparent(call.named_child(0)?);
    if callee.kind() != "navigation_expression" {
        return None;
    }
    let method_node = callee
        .child_by_field_name("suffix")?
        .child_by_field_name("suffix")?;
    let method = text(method_node, ctx.source);
    if !matches!(
        method,
        "map"
            | "compactMap"
            | "flatMap"
            | "filter"
            | "forEach"
            | "first"
            | "last"
            | "contains"
            | "allSatisfy"
            | "firstIndex"
            | "lastIndex"
            | "removeAll"
            | "drop"
            | "prefix"
    ) {
        return None;
    }
    let target = callee.child_by_field_name("target")?;
    let recv_ty = swift_expr_type(target, call, ctx, depth - 1)?;
    match recv_ty {
        SwiftType::Collection(inner) => Some(*inner),
        _ => None,
    }
}

fn swift_lambda_params<'a>(lambda: Node<'a>) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    let Some(ft) = lambda
        .child_by_field_name("type")
        .filter(|n| n.kind() == "lambda_function_type")
    else {
        return out;
    };
    let mut cur = ft.walk();
    for ch in ft.named_children(&mut cur) {
        if ch.kind() == "lambda_function_type_parameters" {
            let mut pcur = ch.walk();
            for p in ch.named_children(&mut pcur) {
                if p.kind() == "lambda_parameter" {
                    out.push(p);
                }
            }
        }
    }
    out
}

fn swift_shorthand_arg_type(from: Node<'_>, ctx: SwiftCtx<'_>, depth: u8) -> Option<SwiftType> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "lambda_literal" {
            if !swift_lambda_params(parent).is_empty() {
                return None;
            }
            return swift_callback_element_type(parent, ctx, depth);
        }
        if matches!(
            parent.kind(),
            "function_declaration" | "init_declaration" | "class_declaration"
        ) {
            return None;
        }
        node = parent;
    }
    None
}

fn swift_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: SwiftCtx<'_>,
    depth: u8,
) -> BindingLookup<SwiftType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "block" | "statements" | "function_body" | "source_file" => {
                let mut cur = scope.walk();
                let mut matched: Option<BindingLookup<SwiftType>> = None;
                for stmt in scope.named_children(&mut cur) {
                    if scope.kind() != "source_file" && stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    match stmt.kind() {
                        "property_declaration" => {
                            if let Some(res) = swift_prop_decl_lookup(stmt, name, ctx, depth) {
                                matched = Some(res);
                            }
                        }
                        "guard_statement" => {
                            let clauses = swift_binding_clauses(stmt);
                            for (ident, ty_ann, init) in clauses {
                                if text(ident, source) == name {
                                    let ty = ty_ann
                                        .and_then(|t| {
                                            swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                        })
                                        .or_else(|| {
                                            if depth == 0 {
                                                return None;
                                            }
                                            if let Some(init_expr) = init {
                                                swift_expr_type(
                                                    init_expr,
                                                    init_expr,
                                                    ctx,
                                                    depth - 1,
                                                )
                                            } else {
                                                // Shorthand `guard let optSvc else { return }`.
                                                match swift_binding_type(stmt, name, ctx, depth - 1)
                                                {
                                                    BindingLookup::Typed(t) => Some(t),
                                                    _ => None,
                                                }
                                            }
                                        });
                                    matched = Some(match ty {
                                        Some(t) => BindingLookup::Typed(t),
                                        None => BindingLookup::UntypedLocal,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "if_statement" | "guard_statement" => {
                let else_start = (0..scope.child_count())
                    .filter_map(|i| scope.child(i as u32))
                    .find(|c| c.kind() == "else")
                    .map(|c| c.start_byte());
                let in_else = else_start.is_some_and(|es| child.start_byte() >= es);
                if !in_else {
                    let clauses = swift_binding_clauses(scope);
                    for (ident, ty_ann, init) in clauses.into_iter().rev() {
                        let clause_end = init.map_or(ident.end_byte(), |e| e.end_byte());
                        if child.start_byte() <= clause_end {
                            continue;
                        }
                        if text(ident, source) == name {
                            let ty = ty_ann
                                .and_then(|t| {
                                    swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                })
                                .or_else(|| {
                                    if depth == 0 {
                                        return None;
                                    }
                                    if let Some(init_expr) = init {
                                        swift_expr_type(init_expr, init_expr, ctx, depth - 1)
                                    } else {
                                        match swift_binding_type(scope, name, ctx, depth - 1) {
                                            BindingLookup::Typed(t) => Some(t),
                                            _ => None,
                                        }
                                    }
                                });
                            return match ty {
                                Some(t) => BindingLookup::Typed(t),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                    }
                }
            }
            "for_statement" if scope.child_by_field_name("collection") != Some(child) => {
                let item = scope.child_by_field_name("item").and_then(|p| {
                    p.child_by_field_name("bound_identifier")
                        .or_else(|| (p.kind() == "simple_identifier").then_some(p))
                });
                if item.is_some_and(|id| text(id, source) == name) {
                    let mut fcur = scope.walk();
                    let ty = scope
                        .named_children(&mut fcur)
                        .find(|c| c.kind() == "type_annotation")
                        .and_then(|t| swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                        .or_else(|| {
                            if depth == 0 {
                                return None;
                            }
                            let coll = scope.child_by_field_name("collection")?;
                            match swift_expr_type(coll, scope, ctx, depth - 1)? {
                                SwiftType::Collection(inner) => Some(*inner),
                                _ => None,
                            }
                        });
                    return match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
            }
            "lambda_literal" => {
                let params = swift_lambda_params(scope);
                if let Some((idx, param)) = params.iter().enumerate().find(|(_, p)| {
                    p.child_by_field_name("name")
                        .is_some_and(|n| text(n, source) == name)
                }) {
                    let explicit = param
                        .child_by_field_name("type")
                        .and_then(|t| swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
                    let ty = explicit.or_else(|| {
                        (idx == 0 && params.len() == 1)
                            .then(|| swift_callback_element_type(scope, ctx, depth))
                            .flatten()
                    });
                    return match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
            }
            "function_declaration" | "init_declaration" => {
                let mut fcur = scope.walk();
                for ch in scope.named_children(&mut fcur) {
                    if ch.kind() == "parameter"
                        && ch != child
                        && ch
                            .child_by_field_name("name")
                            .is_some_and(|n| text(n, source) == name)
                    {
                        return match ch
                            .child_by_field_name("type")
                            .and_then(|t| swift_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                        {
                            Some(t) => BindingLookup::Typed(t),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                }
            }
            "class_declaration" => {
                if let Some(owner) = swift_decl_owner_name(scope, source)
                    && let Some(ty) = ctx.env.lookup_field(&owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn swift_expr_type(
    expr: Node<'_>,
    context: Node<'_>,
    ctx: SwiftCtx<'_>,
    depth: u8,
) -> Option<SwiftType> {
    let expr = swift_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "self_expression" => enclosing_swift_type(context, source).map(SwiftType::Named),
        "super_expression" => swift_superclass_of(context, ctx).map(SwiftType::Named),
        "as_expression" => {
            swift_type_from_node(swift_as_target_type(expr)?, source, MAX_TYPE_UNWRAP_DEPTH)
        }
        "simple_identifier" => {
            let obj_name = text(expr, source);
            if obj_name == "$0" {
                return swift_shorthand_arg_type(context, ctx, depth);
            }
            if obj_name.starts_with('$') {
                return None;
            }
            match swift_binding_type(context, obj_name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => ctx
                    .env
                    .top_level_props
                    .get(obj_name)
                    .and_then(|o| o.clone())
                    .or_else(|| {
                        (is_upper_ident(obj_name) && !swift_is_builtin_type(obj_name))
                            .then(|| SwiftType::Named(obj_name.to_owned()))
                    }),
            }
        }
        "navigation_expression" => {
            if depth == 0 {
                return None;
            }
            let target = expr.child_by_field_name("target")?;
            let prop = text(
                expr.child_by_field_name("suffix")?
                    .child_by_field_name("suffix")?,
                source,
            );
            let owner_ty = swift_expr_type(target, context, ctx, depth - 1)?;
            match owner_ty {
                SwiftType::Collection(inner) if matches!(prop, "first" | "last") => Some(*inner),
                SwiftType::Named(owner) => ctx.env.lookup_field(&owner, prop),
                _ => None,
            }
        }
        "call_expression" => {
            if depth == 0 {
                return None;
            }
            let callee = swift_unwrap_transparent(expr.named_child(0)?);
            match callee.kind() {
                "simple_identifier" => {
                    let fname = text(callee, source);
                    if let Some(owner) = enclosing_swift_type(context, source)
                        && let Some(ret) = ctx.env.lookup_method(&owner, fname)
                    {
                        return Some(ret);
                    }
                    if matches!(
                        swift_binding_type(context, fname, ctx, 0),
                        BindingLookup::NotBound
                    ) {
                        if let Some(ret) = ctx.env.fn_returns.get(fname).and_then(|o| o.clone()) {
                            return Some(ret);
                        }
                        if is_upper_ident(fname) && !swift_is_builtin_type(fname) {
                            return Some(SwiftType::Named(fname.to_owned()));
                        }
                    }
                    None
                }
                "user_type" => swift_type_from_node(callee, source, MAX_TYPE_UNWRAP_DEPTH),
                "navigation_expression" => {
                    let target = callee.child_by_field_name("target")?;
                    let method = text(
                        callee
                            .child_by_field_name("suffix")?
                            .child_by_field_name("suffix")?,
                        source,
                    );
                    let recv_ty = swift_expr_type(target, context, ctx, depth - 1)?;
                    match recv_ty {
                        SwiftType::Collection(inner) => match method {
                            "filter" | "sorted" | "reversed" | "dropFirst" | "dropLast"
                            | "prefix" | "suffix" | "shuffled" => {
                                Some(SwiftType::Collection(inner))
                            }
                            "first" | "last" | "popLast" | "removeFirst" | "removeLast"
                            | "randomElement" => Some(*inner),
                            _ => None,
                        },
                        SwiftType::Named(owner) => ctx.env.lookup_method(&owner, method),
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn swift_receiver_type(name_node: Node<'_>, ctx: SwiftCtx<'_>) -> Option<String> {
    let suffix = name_node
        .parent()
        .filter(|n| n.kind() == "navigation_suffix")?;
    let nav = suffix
        .parent()
        .filter(|n| n.kind() == "navigation_expression")?;
    let call = nav
        .parent()
        .filter(|n| n.kind() == "call_expression" && n.named_child(0) == Some(nav))?;
    let target = nav.child_by_field_name("target")?;
    swift_expr_type(target, call, ctx, MAX_RECEIVER_DEPTH)?
        .as_named()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// PHP receiver resolution
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PhpFileEnv {
    fn_returns: HashMap<String, Option<String>>,
    method_returns: HashMap<(String, String), Option<String>>,
    class_props: HashMap<(String, String), Option<String>>,
    superclasses: HashMap<String, Option<String>>,
}

#[derive(Clone, Copy)]
struct PhpCtx<'a> {
    source: &'a str,
    env: &'a PhpFileEnv,
}

impl PhpFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        walk(root, |node| match node.kind() {
            "function_definition" => {
                if let Some(fname) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    && let Some(ret) = node
                        .child_by_field_name("return_type")
                        .and_then(|t| php_type_from_node(t, source, None, MAX_TYPE_UNWRAP_DEPTH))
                {
                    insert_unique(&mut env.fn_returns, fname.to_owned(), ret);
                }
            }
            "class_declaration"
            | "interface_declaration"
            | "trait_declaration"
            | "enum_declaration" => {
                let Some(owner) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                if node.kind() == "class_declaration"
                    && let Some(sup) = php_superclass_from_decl(node, source)
                {
                    insert_unique(&mut env.superclasses, owner.to_owned(), sup);
                }
                let Some(body) = node.child_by_field_name("body") else {
                    return;
                };
                let mut bcur = body.walk();
                for member in body.named_children(&mut bcur) {
                    match member.kind() {
                        "property_declaration" => {
                            let Some(ty) = member.child_by_field_name("type").and_then(|t| {
                                php_type_from_node(t, source, Some(owner), MAX_TYPE_UNWRAP_DEPTH)
                            }) else {
                                continue;
                            };
                            let mut pcur = member.walk();
                            for child in member.named_children(&mut pcur) {
                                if child.kind() == "property_element"
                                    && let Some(raw) =
                                        child.child_by_field_name("name").map(|n| text(n, source))
                                {
                                    let prop = raw.trim_start_matches('$');
                                    if !prop.is_empty() {
                                        insert_unique(
                                            &mut env.class_props,
                                            (owner.to_owned(), prop.to_owned()),
                                            ty.clone(),
                                        );
                                    }
                                }
                            }
                        }
                        "method_declaration" => {
                            let Some(mname) = member
                                .child_by_field_name("name")
                                .map(|n| text(n, source))
                                .filter(|n| !n.is_empty())
                            else {
                                continue;
                            };
                            if let Some(ret) =
                                member.child_by_field_name("return_type").and_then(|t| {
                                    php_type_from_node(
                                        t,
                                        source,
                                        Some(owner),
                                        MAX_TYPE_UNWRAP_DEPTH,
                                    )
                                })
                            {
                                insert_unique(
                                    &mut env.method_returns,
                                    (owner.to_owned(), mname.to_owned()),
                                    ret,
                                );
                            }
                            if mname == "__construct" {
                                let mut param_types: HashMap<&str, String> = HashMap::new();
                                if let Some(params) = member.child_by_field_name("parameters") {
                                    let mut pcur = params.walk();
                                    for param in params.named_children(&mut pcur) {
                                        let pname = param
                                            .child_by_field_name("name")
                                            .map(|n| text(n, source));
                                        let pty = param.child_by_field_name("type").and_then(|t| {
                                            php_type_from_node(
                                                t,
                                                source,
                                                Some(owner),
                                                MAX_TYPE_UNWRAP_DEPTH,
                                            )
                                        });
                                        if let (Some(pn), Some(pt)) = (pname, pty) {
                                            if param.kind() == "property_promotion_parameter" {
                                                let prop = pn.trim_start_matches('$');
                                                if !prop.is_empty() {
                                                    insert_unique(
                                                        &mut env.class_props,
                                                        (owner.to_owned(), prop.to_owned()),
                                                        pt.clone(),
                                                    );
                                                }
                                            }
                                            param_types.insert(pn, pt);
                                        }
                                    }
                                }
                                if let Some(mbody) = member.child_by_field_name("body") {
                                    walk(mbody, |n| {
                                        if n.kind() != "assignment_expression" {
                                            return;
                                        }
                                        let (Some(left), Some(right)) = (
                                            n.child_by_field_name("left"),
                                            n.child_by_field_name("right"),
                                        ) else {
                                            return;
                                        };
                                        if left.kind() == "member_access_expression"
                                            && left
                                                .child_by_field_name("object")
                                                .is_some_and(|o| text(o, source) == "$this")
                                            && let Some(prop) = left
                                                .child_by_field_name("name")
                                                .map(|m| text(m, source))
                                                .filter(|p| !p.is_empty())
                                        {
                                            let right = php_unwrap_transparent(right);
                                            let ty = php_new_expr_type(right, source, Some(owner))
                                                .or_else(|| {
                                                    (right.kind() == "variable_name")
                                                        .then(|| {
                                                            param_types
                                                                .get(text(right, source))
                                                                .cloned()
                                                        })
                                                        .flatten()
                                                });
                                            if let Some(ty) = ty {
                                                insert_unique(
                                                    &mut env.class_props,
                                                    (owner.to_owned(), prop.to_owned()),
                                                    ty,
                                                );
                                            }
                                        }
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        });
        env
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<String> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self
                .method_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }

    fn lookup_prop(&self, owner: &str, prop: &str) -> Option<String> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self.class_props.get(&(cur.to_owned(), prop.to_owned())) {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }
}

fn php_is_null_type(node: Node<'_>, source: &str) -> bool {
    let raw = text(node, source);
    raw.eq_ignore_ascii_case("null")
}

fn php_is_builtin_type(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "parent"
            | "int"
            | "integer"
            | "string"
            | "bool"
            | "boolean"
            | "float"
            | "double"
            | "array"
            | "mixed"
            | "void"
            | "object"
            | "callable"
            | "iterable"
            | "null"
            | "never"
            | "false"
            | "true"
            | "resource"
    )
}

fn php_type_from_node(
    node: Node<'_>,
    source: &str,
    self_class: Option<&str>,
    depth: u8,
) -> Option<String> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "optional_type" | "named_type" => {
            php_type_from_node(node.named_child(0)?, source, self_class, depth - 1)
        }
        "union_type" => {
            let mut cur = node.walk();
            let mut non_null = node
                .named_children(&mut cur)
                .filter(|c| !php_is_null_type(*c, source));
            let only = non_null.next()?;
            if non_null.next().is_some() {
                return None;
            }
            php_type_from_node(only, source, self_class, depth - 1)
        }
        "qualified_name" | "relative_name" => {
            let mut cur = node.walk();
            let last = node
                .named_children(&mut cur)
                .filter(|c| c.kind() == "name")
                .last()?;
            php_type_from_node(last, source, self_class, depth - 1)
        }
        "name" => {
            let name = text(node, source);
            if matches!(name, "self" | "static") {
                return self_class.map(str::to_owned);
            }
            (!name.is_empty() && !php_is_builtin_type(name)).then(|| name.to_owned())
        }
        _ => None,
    }
}

fn php_superclass_from_decl(class_decl: Node<'_>, source: &str) -> Option<String> {
    let mut cur = class_decl.walk();
    let clause = class_decl
        .named_children(&mut cur)
        .find(|c| c.kind() == "base_clause")?;
    let mut bcur = clause.walk();
    let bases: Vec<Node<'_>> = clause.named_children(&mut bcur).collect();
    if bases.len() != 1 {
        return None;
    }
    php_type_from_node(bases[0], source, None, MAX_TYPE_UNWRAP_DEPTH)
}

fn php_superclass_of(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "class_declaration" {
            return php_superclass_from_decl(parent, source);
        }
        if matches!(
            parent.kind(),
            "interface_declaration" | "trait_declaration" | "enum_declaration"
        ) {
            return None;
        }
        node = parent;
    }
    None
}

fn php_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        if node.kind() == "parenthesized_expression" {
            let Some(inner) = node.named_child(0) else {
                break;
            };
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn php_new_expr_type(node: Node<'_>, source: &str, self_class: Option<&str>) -> Option<String> {
    if node.kind() != "object_creation_expression" {
        return None;
    }
    let mut cur = node.walk();
    for child in node.named_children(&mut cur) {
        if child.kind() == "arguments" {
            break;
        }
        if let Some(ty) = php_type_from_node(child, source, self_class, MAX_TYPE_UNWRAP_DEPTH) {
            return Some(ty);
        }
    }
    None
}

fn enclosing_php_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "class_declaration"
                | "interface_declaration"
                | "trait_declaration"
                | "enum_declaration"
        ) {
            return parent
                .child_by_field_name("name")
                .map(|n| text(n, source).to_owned());
        }
        node = parent;
    }
    None
}

fn php_binding_type(
    from: Node<'_>,
    var_name: &str,
    ctx: PhpCtx<'_>,
    depth: u8,
) -> BindingLookup<String> {
    let source = ctx.source;
    let self_cls = enclosing_php_type(from, source);
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "compound_statement" | "program" => {
                let mut cur = scope.walk();
                let mut matched: Option<BindingLookup<String>> = None;
                for stmt in scope.named_children(&mut cur) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    let assign = if stmt.kind() == "expression_statement" {
                        stmt.named_child(0)
                    } else {
                        Some(stmt)
                    };
                    let Some(assign) = assign.filter(|n| n.kind() == "assignment_expression")
                    else {
                        continue;
                    };
                    if assign
                        .child_by_field_name("left")
                        .is_some_and(|l| l.kind() == "variable_name" && text(l, source) == var_name)
                    {
                        let ty = assign.child_by_field_name("right").and_then(|r| {
                            if depth > 0 {
                                php_expr_type(r, stmt, ctx, depth - 1)
                            } else {
                                php_new_expr_type(
                                    php_unwrap_transparent(r),
                                    source,
                                    self_cls.as_deref(),
                                )
                            }
                        });
                        matched = Some(match ty {
                            Some(ty) => BindingLookup::Typed(ty),
                            None => BindingLookup::UntypedLocal,
                        });
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "method_declaration"
            | "function_definition"
            | "anonymous_function_creation_expression"
            | "arrow_function" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        if matches!(
                            param.kind(),
                            "simple_parameter" | "property_promotion_parameter"
                        ) && param
                            .child_by_field_name("name")
                            .is_some_and(|n| text(n, source) == var_name)
                        {
                            return match param.child_by_field_name("type").and_then(|t| {
                                php_type_from_node(
                                    t,
                                    source,
                                    self_cls.as_deref(),
                                    MAX_TYPE_UNWRAP_DEPTH,
                                )
                            }) {
                                Some(t) => BindingLookup::Typed(t),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                    }
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn php_expr_type(expr: Node<'_>, context: Node<'_>, ctx: PhpCtx<'_>, depth: u8) -> Option<String> {
    let expr = php_unwrap_transparent(expr);
    let source = ctx.source;
    let self_cls = enclosing_php_type(context, source);
    match expr.kind() {
        "object_creation_expression" => php_new_expr_type(expr, source, self_cls.as_deref()),
        "variable_name" => {
            let var = text(expr, source);
            if var == "$this" {
                self_cls
            } else if let BindingLookup::Typed(ty) = php_binding_type(context, var, ctx, depth) {
                Some(ty)
            } else {
                None
            }
        }
        "member_access_expression" | "nullsafe_member_access_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            let prop = text(expr.child_by_field_name("name")?, source);
            let owner = php_expr_type(obj, context, ctx, depth - 1)?;
            ctx.env.lookup_prop(&owner, prop)
        }
        "member_call_expression" | "nullsafe_member_call_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            let method = text(expr.child_by_field_name("name")?, source);
            let owner = php_expr_type(obj, context, ctx, depth - 1)?;
            ctx.env.lookup_method(&owner, method)
        }
        "scoped_call_expression" => {
            if depth == 0 {
                return None;
            }
            let scope = expr.child_by_field_name("scope")?;
            let method = text(expr.child_by_field_name("name")?, source);
            let raw = text(scope, source);
            let owner = match raw {
                "self" | "static" => self_cls?,
                "parent" => php_superclass_of(context, source)?,
                _ => php_type_from_node(scope, source, self_cls.as_deref(), MAX_TYPE_UNWRAP_DEPTH)?,
            };
            ctx.env.lookup_method(&owner, method)
        }
        "function_call_expression" => {
            if depth == 0 {
                return None;
            }
            let func = expr.child_by_field_name("function")?;
            let fname = match func.kind() {
                "name" => text(func, source),
                "qualified_name" => {
                    let mut cur = func.walk();
                    text(
                        func.named_children(&mut cur)
                            .filter(|c| c.kind() == "name")
                            .last()?,
                        source,
                    )
                }
                _ => return None,
            };
            ctx.env.fn_returns.get(fname).and_then(|o| o.clone())
        }
        _ => None,
    }
}

fn php_receiver_type(name_node: Node<'_>, ctx: PhpCtx<'_>) -> Option<String> {
    let source = ctx.source;
    let parent = name_node.parent()?;
    match parent.kind() {
        "scoped_call_expression" if parent.child_by_field_name("name") == Some(name_node) => {
            let scope = parent.child_by_field_name("scope")?;
            let raw = text(scope, source);
            match raw {
                "self" | "static" => enclosing_php_type(parent, source),
                "parent" => php_superclass_of(parent, source),
                _ => php_type_from_node(scope, source, None, MAX_TYPE_UNWRAP_DEPTH),
            }
        }
        "member_call_expression" | "nullsafe_member_call_expression"
            if parent.child_by_field_name("name") == Some(name_node) =>
        {
            let obj = parent.child_by_field_name("object")?;
            php_expr_type(obj, parent, ctx, MAX_RECEIVER_DEPTH)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Ruby / Dart / C++ receiver resolution
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RubyFileEnv {
    class_ivars: HashMap<(String, String), Option<String>>,
}

#[derive(Clone, Copy)]
struct RubyCtx<'a> {
    source: &'a str,
    env: &'a RubyFileEnv,
}

impl RubyFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        walk(root, |node| {
            if !matches!(node.kind(), "assignment" | "operator_assignment") {
                return;
            }
            let Some(left) = node.child_by_field_name("left") else {
                return;
            };
            if left.kind() != "instance_variable" {
                return;
            }
            let Some(right) = node.child_by_field_name("right") else {
                return;
            };
            let Some(owner) = enclosing_ruby_type(node, source) else {
                return;
            };
            let ivar = text(left, source);
            if ivar.is_empty() {
                return;
            }
            if let Some(ty) = ruby_new_call_type(ruby_unwrap_transparent(right), source) {
                insert_unique(&mut env.class_ivars, (owner, ivar.to_owned()), ty);
            } else {
                // Any non-ctor assignment to the same ivar makes its class-wide type ambiguous.
                env.class_ivars.insert((owner, ivar.to_owned()), None);
            }
        });
        env
    }
}

fn ruby_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        if node.kind() == "parenthesized_statements" && node.named_child_count() == 1 {
            let Some(inner) = node.named_child(0) else {
                break;
            };
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn ruby_const_leaf(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "constant" => {
            let name = text(node, source);
            (!name.is_empty()).then(|| name.to_owned())
        }
        "scope_resolution" => node
            .child_by_field_name("name")
            .map(|n| text(n, source))
            .filter(|n| !n.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

fn ruby_new_call_type(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "call" {
        return None;
    }
    let method = text(node.child_by_field_name("method")?, source);
    if method != "new" {
        return None;
    }
    ruby_const_leaf(node.child_by_field_name("receiver")?, source)
}

fn enclosing_ruby_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(parent.kind(), "class" | "module")
            && let Some(name) = parent.child_by_field_name("name")
        {
            let raw = text(name, source);
            let leaf = raw.rsplit("::").next().unwrap_or(raw);
            return (!leaf.is_empty()).then(|| leaf.to_owned());
        }
        if parent.kind() == "singleton_class"
            && let Some(val) = parent.child_by_field_name("value")
            && let Some(leaf) = ruby_const_leaf(val, source)
        {
            return Some(leaf);
        }
        node = parent;
    }
    None
}

fn ruby_local_binding_type(
    from: Node<'_>,
    var: &str,
    var_kind: &str,
    ctx: RubyCtx<'_>,
    depth: u8,
) -> Option<String> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        if matches!(
            scope.kind(),
            "body_statement" | "program" | "do_block" | "block"
        ) {
            let mut cur = scope.walk();
            let mut matched: Option<BindingLookup<String>> = None;
            for stmt in scope.named_children(&mut cur) {
                if stmt.start_byte() >= child.start_byte() {
                    break;
                }
                if matches!(stmt.kind(), "assignment" | "operator_assignment")
                    && stmt
                        .child_by_field_name("left")
                        .is_some_and(|l| l.kind() == var_kind && text(l, source) == var)
                {
                    let ty = stmt.child_by_field_name("right").and_then(|r| {
                        if depth > 0 {
                            ruby_expr_type(r, stmt, ctx, depth - 1)
                        } else {
                            ruby_new_call_type(ruby_unwrap_transparent(r), source)
                        }
                    });
                    matched = Some(match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    });
                }
            }
            if let Some(found) = matched {
                return match found {
                    BindingLookup::Typed(ty) => Some(ty),
                    _ => None,
                };
            }
        }
        child = scope;
    }
    None
}

fn ruby_expr_type(
    expr: Node<'_>,
    context: Node<'_>,
    ctx: RubyCtx<'_>,
    depth: u8,
) -> Option<String> {
    let expr = ruby_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "self" => enclosing_ruby_type(context, source),
        "constant" | "scope_resolution" => ruby_const_leaf(expr, source),
        "call" => ruby_new_call_type(expr, source),
        "instance_variable" => {
            let ivar = text(expr, source);
            if let Some(owner) = enclosing_ruby_type(context, source) {
                ctx.env
                    .class_ivars
                    .get(&(owner, ivar.to_owned()))
                    .and_then(|o| o.clone())
            } else {
                ruby_local_binding_type(context, ivar, "instance_variable", ctx, depth)
            }
        }
        "identifier" => {
            let var = text(expr, source);
            ruby_local_binding_type(context, var, "identifier", ctx, depth)
        }
        _ => None,
    }
}

fn ruby_receiver_type(name_node: Node<'_>, ctx: RubyCtx<'_>) -> Option<String> {
    let call = name_node.parent().filter(|n| n.kind() == "call")?;
    if call.child_by_field_name("method") != Some(name_node) {
        return None;
    }
    let receiver = call.child_by_field_name("receiver")?;
    ruby_expr_type(receiver, call, ctx, MAX_RECEIVER_DEPTH)
}

// ---------------------------------------------------------------------------
// Dart receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum DartType {
    Named(String),
    Future(Box<DartType>),
    Collection(Box<DartType>),
}

impl DartType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name),
            _ => None,
        }
    }
}

#[derive(Default)]
struct DartFileEnv {
    fn_returns: HashMap<String, Option<DartType>>,
    member_returns: HashMap<(String, String), Option<DartType>>,
    member_fields: HashMap<(String, String), Option<DartType>>,
    top_level_vars: HashMap<String, Option<DartType>>,
    superclasses: HashMap<String, Option<String>>,
}

#[derive(Clone, Copy)]
struct DartCtx<'a> {
    source: &'a str,
    env: &'a DartFileEnv,
}

impl DartFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        let mut rcur = root.walk();
        for item in root.named_children(&mut rcur) {
            match item.kind() {
                "function_declaration" => {
                    if let Some(sig) = item.child_by_field_name("signature") {
                        match sig.kind() {
                            "function_signature" => {
                                if let Some(fname) = sig
                                    .child_by_field_name("name")
                                    .map(|n| text(n, source))
                                    .filter(|n| !n.is_empty())
                                    && let Some(ret) =
                                        sig.child_by_field_name("return_type").and_then(|t| {
                                            dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                        })
                                {
                                    insert_unique(&mut env.fn_returns, fname.to_owned(), ret);
                                }
                            }
                            "getter_signature" => {
                                if let Some(gname) = sig
                                    .child_by_field_name("name")
                                    .map(|n| text(n, source))
                                    .filter(|n| !n.is_empty())
                                    && let Some(ret) =
                                        sig.child_by_field_name("return_type").and_then(|t| {
                                            dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH)
                                        })
                                {
                                    insert_unique(&mut env.top_level_vars, gname.to_owned(), ret);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "top_level_variable_declaration" => {
                    let explicit = item
                        .child_by_field_name("type")
                        .or_else(|| {
                            let mut tcur = item.walk();
                            item.named_children(&mut tcur).find(|c| c.kind() == "type")
                        })
                        .and_then(|t| dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
                    let mut cur = item.walk();
                    for ch in item.named_children(&mut cur) {
                        if matches!(
                            ch.kind(),
                            "initialized_identifier_list" | "static_final_declaration_list"
                        ) {
                            let mut icur = ch.walk();
                            for decl in ch.named_children(&mut icur) {
                                if let Some(vname) = decl
                                    .child_by_field_name("name")
                                    .map(|n| text(n, source))
                                    .filter(|n| !n.is_empty())
                                    && let Some(ty) = explicit.clone().or_else(|| {
                                        decl.child_by_field_name("value")
                                            .and_then(|v| dart_simple_value_type(v, source))
                                    })
                                {
                                    insert_unique(&mut env.top_level_vars, vname.to_owned(), ty);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        walk(root, |node| {
            if !matches!(
                node.kind(),
                "class_declaration"
                    | "mixin_declaration"
                    | "extension_declaration"
                    | "enum_declaration"
            ) {
                return;
            }
            let Some(owner) = dart_decl_owner_name(node, source) else {
                return;
            };
            if node.kind() == "class_declaration"
                && let Some(sup) = dart_superclass_from_decl(node, source)
            {
                insert_unique(&mut env.superclasses, owner.clone(), sup);
            }
            let Some(body) = node.child_by_field_name("body") else {
                return;
            };
            let mut bcur = body.walk();
            for member in body.named_children(&mut bcur) {
                env.index_member(&owner, member, source);
            }
        });
        env
    }

    fn index_member(&mut self, owner: &str, member: Node<'_>, source: &str) {
        match member.kind() {
            "member_declaration" => {
                let mut cur = member.walk();
                for inner in member.named_children(&mut cur) {
                    self.index_member(owner, inner, source);
                }
            }
            "method_declaration" => {
                if let Some(msig) = member.child_by_field_name("signature") {
                    let mut scur = msig.walk();
                    for sig in msig.named_children(&mut scur) {
                        self.index_signature(owner, sig, source);
                    }
                }
            }
            "declaration" => {
                let mut cur = member.walk();
                let mut explicit_ty = None;
                for ch in member.named_children(&mut cur) {
                    match ch.kind() {
                        "type" => {
                            explicit_ty = dart_type_from_node(ch, source, MAX_TYPE_UNWRAP_DEPTH);
                        }
                        "function_signature"
                        | "getter_signature"
                        | "constructor_signature"
                        | "constant_constructor_signature"
                        | "factory_constructor_signature"
                        | "redirecting_factory_constructor_signature" => {
                            self.index_signature(owner, ch, source);
                        }
                        "initialized_identifier_list" | "static_final_declaration_list" => {
                            let mut icur = ch.walk();
                            for decl in ch.named_children(&mut icur) {
                                if let Some(fname) = decl
                                    .child_by_field_name("name")
                                    .map(|n| text(n, source))
                                    .filter(|n| !n.is_empty())
                                    && let Some(ty) = explicit_ty.clone().or_else(|| {
                                        decl.child_by_field_name("value")
                                            .and_then(|v| dart_simple_value_type(v, source))
                                    })
                                {
                                    insert_unique(
                                        &mut self.member_fields,
                                        (owner.to_owned(), fname.to_owned()),
                                        ty,
                                    );
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn index_signature(&mut self, owner: &str, sig: Node<'_>, source: &str) {
        match sig.kind() {
            "function_signature" => {
                if let Some(mname) = sig
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    && let Some(ret) = sig
                        .child_by_field_name("return_type")
                        .and_then(|t| dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                {
                    insert_unique(
                        &mut self.member_returns,
                        (owner.to_owned(), mname.to_owned()),
                        ret,
                    );
                }
            }
            "getter_signature" => {
                if let Some(gname) = sig
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    && let Some(ret) = sig
                        .child_by_field_name("return_type")
                        .and_then(|t| dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                {
                    insert_unique(
                        &mut self.member_fields,
                        (owner.to_owned(), gname.to_owned()),
                        ret,
                    );
                }
            }
            "constructor_signature"
            | "constant_constructor_signature"
            | "factory_constructor_signature"
            | "redirecting_factory_constructor_signature" => {
                // Named constructors (`OrderService.named()`) return `OrderService`.
                let mut cur = sig.walk();
                let idents: Vec<&str> = sig
                    .named_children(&mut cur)
                    .filter(|c| c.kind() == "identifier")
                    .map(|c| text(c, source))
                    .filter(|n| !n.is_empty())
                    .collect();
                if idents.len() >= 2 {
                    let ctor_name = idents[idents.len() - 1];
                    insert_unique(
                        &mut self.member_returns,
                        (owner.to_owned(), ctor_name.to_owned()),
                        DartType::Named(owner.to_owned()),
                    );
                }
            }
            _ => {}
        }
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<DartType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self
                .member_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }

    fn lookup_field(&self, owner: &str, field: &str) -> Option<DartType> {
        let mut cur = owner;
        let mut visited: HashSet<&str> = HashSet::new();
        for _ in 0..MAX_RECEIVER_DEPTH {
            if !visited.insert(cur) {
                break;
            }
            if let Some(entry) = self.member_fields.get(&(cur.to_owned(), field.to_owned())) {
                return entry.clone();
            }
            match self.superclasses.get(cur) {
                Some(Some(sup)) => cur = sup.as_str(),
                _ => break,
            }
        }
        None
    }
}

fn dart_is_builtin_type(name: &str) -> bool {
    matches!(
        name,
        "var"
            | "final"
            | "const"
            | "void"
            | "dynamic"
            | "Object"
            | "Null"
            | "Never"
            | "String"
            | "int"
            | "double"
            | "num"
            | "bool"
            | "Function"
            | "Type"
            | "Symbol"
            | "Future"
            | "FutureOr"
            | "Stream"
            | "List"
            | "Set"
            | "Iterable"
            | "Iterator"
            | "Queue"
            | "Map"
    )
}

fn dart_is_future_builtin_method(method: &str) -> bool {
    matches!(
        method,
        "then" | "catchError" | "whenComplete" | "timeout" | "asStream"
    )
}

fn dart_leaf_type_name<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if node.kind() == "type_identifier" {
        let name = text(node, source);
        return (!name.is_empty()).then_some(name);
    }
    if node.kind() == "type" {
        let mut cur = node.walk();
        let leaf = node
            .named_children(&mut cur)
            .filter(|c| c.kind() == "type_identifier")
            .last()?;
        let name = text(leaf, source);
        return (!name.is_empty()).then_some(name);
    }
    None
}

fn dart_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<DartType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "type" => {
            let base = dart_leaf_type_name(node, source)?;
            let mut cur = node.walk();
            let first_arg = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "type_arguments")
                .and_then(|ta| ta.named_child(0));
            match base {
                "Future" | "FutureOr" => {
                    let inner = dart_type_from_node(first_arg?, source, depth - 1)?;
                    Some(DartType::Future(Box::new(inner)))
                }
                "List"
                | "Set"
                | "Iterable"
                | "Queue"
                | "UnmodifiableListView"
                | "UnmodifiableSetView" => {
                    let inner = dart_type_from_node(first_arg?, source, depth - 1)?;
                    Some(DartType::Collection(Box::new(inner)))
                }
                other => (!dart_is_builtin_type(other)).then(|| DartType::Named(other.to_owned())),
            }
        }
        "type_identifier" => {
            let name = text(node, source);
            (!name.is_empty() && !dart_is_builtin_type(name))
                .then(|| DartType::Named(name.to_owned()))
        }
        _ => None,
    }
}

fn dart_decl_owner_name(decl: Node<'_>, source: &str) -> Option<String> {
    if decl.kind() == "extension_declaration"
        && let Some(ext_cls) = decl.child_by_field_name("class")
        && let Some(leaf) = dart_leaf_type_name(ext_cls, source)
    {
        return Some(leaf.to_owned());
    }
    decl.child_by_field_name("name")
        .map(|n| text(n, source))
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
}

fn dart_superclass_from_decl(decl: Node<'_>, source: &str) -> Option<String> {
    let sup = decl.child_by_field_name("superclass")?;
    let ty = sup.child_by_field_name("type")?;
    let leaf = dart_leaf_type_name(ty, source)?;
    (!dart_is_builtin_type(leaf)).then(|| leaf.to_owned())
}

fn dart_superclass_of(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if parent.kind() == "class_declaration" {
            return dart_superclass_from_decl(parent, source);
        }
        if matches!(
            parent.kind(),
            "mixin_declaration" | "extension_declaration" | "enum_declaration"
        ) {
            return None;
        }
        node = parent;
    }
    None
}

fn enclosing_dart_type(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(parent) = node.parent() {
        if matches!(
            parent.kind(),
            "class_declaration"
                | "mixin_declaration"
                | "extension_declaration"
                | "enum_declaration"
        ) {
            return dart_decl_owner_name(parent, source);
        }
        node = parent;
    }
    None
}

fn dart_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "null_assertion_expression" => {
                let Some(inner) = node
                    .child_by_field_name("value")
                    .or_else(|| node.named_child(0))
                else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn dart_is_directly_awaited(mut node: Node<'_>) -> bool {
    for _ in 0..4 {
        let Some(parent) = node.parent() else {
            return false;
        };
        match parent.kind() {
            "await_expression" => return true,
            "parenthesized_expression" | "null_assertion_expression" => node = parent,
            _ => return false,
        }
    }
    false
}

fn dart_simple_value_type(value: Node<'_>, source: &str) -> Option<DartType> {
    let value = dart_unwrap_transparent(value);
    match value.kind() {
        "new_expression" | "const_object_expression" => dart_type_from_node(
            value.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "type_cast_expression" => {
            let mut cur = value.walk();
            let tc = value
                .named_children(&mut cur)
                .find(|c| c.kind() == "type_cast")?;
            let mut tcur = tc.walk();
            let ty = tc.named_children(&mut tcur).find(|c| c.kind() == "type")?;
            dart_type_from_node(ty, source, MAX_TYPE_UNWRAP_DEPTH)
        }
        "call_expression" => {
            let func = value.child_by_field_name("function")?;
            if func.kind() == "identifier" {
                let name = text(func, source);
                return (is_upper_ident(name) && !dart_is_builtin_type(name))
                    .then(|| DartType::Named(name.to_owned()));
            }
            None
        }
        _ => None,
    }
}

fn dart_callback_element_type(
    func_expr: Node<'_>,
    ctx: DartCtx<'_>,
    depth: u8,
) -> Option<DartType> {
    if depth == 0 {
        return None;
    }
    let mut arg = func_expr;
    while let Some(parent) = arg
        .parent()
        .filter(|p| p.kind() == "parenthesized_expression")
    {
        arg = parent;
    }
    let args = arg.parent().filter(|p| p.kind() == "arguments")?;
    if args.named_child(0) != Some(arg) {
        return None;
    }
    let call = args.parent().filter(|p| {
        p.kind() == "call_expression" && p.child_by_field_name("arguments") == Some(args)
    })?;
    let func = dart_unwrap_transparent(call.child_by_field_name("function")?);
    if !matches!(
        func.kind(),
        "member_expression" | "null_aware_member_expression"
    ) {
        return None;
    }
    let method = text(func.child_by_field_name("property")?, ctx.source);
    let obj = func.child_by_field_name("object")?;
    let recv_ty = dart_expr_type(obj, call, ctx, depth - 1)?;
    match recv_ty {
        DartType::Collection(inner)
            if matches!(
                method,
                "map"
                    | "where"
                    | "expand"
                    | "forEach"
                    | "any"
                    | "every"
                    | "firstWhere"
                    | "lastWhere"
                    | "singleWhere"
                    | "takeWhile"
                    | "skipWhile"
                    | "removeWhere"
                    | "retainWhere"
                    | "indexWhere"
                    | "lastIndexWhere"
            ) =>
        {
            Some(*inner)
        }
        DartType::Future(inner) if method == "then" => Some(*inner),
        _ => None,
    }
}

fn dart_formal_param_info(param: Node<'_>, source: &str) -> Option<(String, Option<DartType>)> {
    let mut cur = param.walk();
    let mut ty_node = None;
    let mut fallback_ident = None;
    for ch in param.named_children(&mut cur) {
        if ch.kind() == "type" && ty_node.is_none() {
            ty_node = Some(ch);
        } else if ch.kind() == "identifier" && fallback_ident.is_none() {
            fallback_ident = Some(ch);
        }
    }
    let name_node = param.child_by_field_name("name").or(fallback_ident)?;
    let name = text(name_node, source);
    if name.is_empty() {
        return None;
    }
    let ty = ty_node.and_then(|t| dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
    Some((name.to_owned(), ty))
}

fn dart_local_var_lookup(
    decl_stmt: Node<'_>,
    name: &str,
    ctx: DartCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<DartType>> {
    let source = ctx.source;
    let mut cur = decl_stmt.walk();
    for ch in decl_stmt.named_children(&mut cur) {
        if ch.kind() != "initialized_variable_declaration" {
            continue;
        }
        let mut tcur = ch.walk();
        let explicit_ty = ch
            .named_children(&mut tcur)
            .find(|c| c.kind() == "type")
            .and_then(|t| dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
        if ch
            .child_by_field_name("name")
            .is_some_and(|n| text(n, source) == name)
        {
            let ty = explicit_ty.or_else(|| {
                let val = ch.child_by_field_name("value")?;
                if depth > 0 {
                    dart_expr_type(val, decl_stmt, ctx, depth - 1)
                } else {
                    dart_simple_value_type(val, source)
                }
            });
            return Some(match ty {
                Some(t) => BindingLookup::Typed(t),
                None => BindingLookup::UntypedLocal,
            });
        }
        let mut icur = ch.walk();
        for extra in ch.named_children(&mut icur) {
            if extra.kind() == "initialized_identifier"
                && extra
                    .child_by_field_name("name")
                    .is_some_and(|n| text(n, source) == name)
            {
                let ty = explicit_ty.clone().or_else(|| {
                    let val = extra.child_by_field_name("value")?;
                    if depth > 0 {
                        dart_expr_type(val, decl_stmt, ctx, depth - 1)
                    } else {
                        dart_simple_value_type(val, source)
                    }
                });
                return Some(match ty {
                    Some(t) => BindingLookup::Typed(t),
                    None => BindingLookup::UntypedLocal,
                });
            }
        }
    }
    None
}

fn dart_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: DartCtx<'_>,
    depth: u8,
) -> BindingLookup<DartType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "block" => {
                let mut cur = scope.walk();
                let mut matched: Option<BindingLookup<DartType>> = None;
                for stmt in scope.named_children(&mut cur) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if stmt.kind() == "local_variable_declaration"
                        && let Some(res) = dart_local_var_lookup(stmt, name, ctx, depth)
                    {
                        matched = Some(res);
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "for_statement" | "for_element"
                if scope.child_by_field_name("value") != Some(child) =>
            {
                if scope
                    .child_by_field_name("name")
                    .is_some_and(|n| text(n, source) == name)
                {
                    let mut fcur = scope.walk();
                    let explicit = scope
                        .named_children(&mut fcur)
                        .find(|c| c.kind() == "type")
                        .and_then(|t| dart_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
                    let ty = explicit.or_else(|| {
                        if depth == 0 {
                            return None;
                        }
                        let val = scope.child_by_field_name("value")?;
                        match dart_expr_type(val, scope, ctx, depth - 1)? {
                            DartType::Collection(inner) => Some(*inner),
                            _ => None,
                        }
                    });
                    return match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
                if let Some(init) = scope.child_by_field_name("init")
                    && init != child
                    && init.kind() == "local_variable_declaration"
                    && let Some(res) = dart_local_var_lookup(init, name, ctx, depth)
                {
                    return res;
                }
            }
            "function_expression" if scope.child_by_field_name("parameters") != Some(child) => {
                if let Some(params) = scope.child_by_field_name("parameters") {
                    let mut pcur = params.walk();
                    let plist: Vec<Node<'_>> = params
                        .named_children(&mut pcur)
                        .filter(|c| c.kind() == "formal_parameter")
                        .collect();
                    if let Some((idx, param)) = plist.iter().enumerate().find(|(_, p)| {
                        dart_formal_param_info(**p, source).is_some_and(|(pn, _)| pn == name)
                    }) {
                        let explicit = dart_formal_param_info(*param, source).and_then(|(_, t)| t);
                        let ty = explicit.or_else(|| {
                            (idx == 0)
                                .then(|| dart_callback_element_type(scope, ctx, depth))
                                .flatten()
                        });
                        return match ty {
                            Some(t) => BindingLookup::Typed(t),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                }
            }
            "method_declaration" | "function_declaration" => {
                if let Some(sig_outer) = scope.child_by_field_name("signature") {
                    let sig = if sig_outer.kind() == "method_signature" {
                        sig_outer.named_child(0)
                    } else {
                        Some(sig_outer)
                    };
                    if let Some(params) = sig.and_then(|s| s.child_by_field_name("parameters"))
                        && params != child
                    {
                        let mut found = None;
                        walk(params, |p| {
                            if found.is_some() || p.kind() != "formal_parameter" {
                                return;
                            }
                            if let Some((pn, ty)) = dart_formal_param_info(p, source)
                                && pn == name
                            {
                                found = Some(match ty {
                                    Some(t) => BindingLookup::Typed(t),
                                    None => BindingLookup::UntypedLocal,
                                });
                            }
                        });
                        if let Some(res) = found {
                            return res;
                        }
                    }
                }
            }
            "class_declaration"
            | "mixin_declaration"
            | "extension_declaration"
            | "enum_declaration" => {
                if let Some(owner) = dart_decl_owner_name(scope, source)
                    && let Some(ty) = ctx.env.lookup_field(&owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn dart_expr_type(
    expr: Node<'_>,
    context: Node<'_>,
    ctx: DartCtx<'_>,
    depth: u8,
) -> Option<DartType> {
    let expr = dart_unwrap_transparent(expr);
    let source = ctx.source;
    match expr.kind() {
        "this" => enclosing_dart_type(context, source).map(DartType::Named),
        "super" => dart_superclass_of(context, source).map(DartType::Named),
        "new_expression" | "const_object_expression" => dart_type_from_node(
            expr.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "type_cast_expression" => dart_simple_value_type(expr, source),
        "await_expression" => {
            if depth == 0 {
                return None;
            }
            let inner_expr = expr.named_child(0)?;
            let ty = dart_expr_type(inner_expr, context, ctx, depth - 1)?;
            Some(match ty {
                DartType::Future(inner) => *inner,
                other => other,
            })
        }
        "unary_expression" => {
            let child = expr.named_child(0)?;
            if child.kind() == "await_expression" {
                return dart_expr_type(child, context, ctx, depth);
            }
            None
        }
        "index_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            match dart_expr_type(obj, context, ctx, depth - 1)? {
                DartType::Collection(inner) => Some(*inner),
                _ => None,
            }
        }
        "identifier" => {
            let name = text(expr, source);
            match dart_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => ctx
                    .env
                    .top_level_vars
                    .get(name)
                    .and_then(|o| o.clone())
                    .or_else(|| {
                        (is_upper_ident(name) && !dart_is_builtin_type(name))
                            .then(|| DartType::Named(name.to_owned()))
                    }),
            }
        }
        "member_expression" | "null_aware_member_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            let prop = text(expr.child_by_field_name("property")?, source);
            let owner_ty = dart_expr_type(obj, context, ctx, depth - 1)?;
            match owner_ty {
                DartType::Collection(inner) => match prop {
                    "first" | "last" | "single" | "firstOrNull" | "lastOrNull" | "singleOrNull" => {
                        Some(*inner)
                    }
                    "reversed" => Some(DartType::Collection(inner)),
                    _ => None,
                },
                DartType::Named(owner) => ctx.env.lookup_field(&owner, prop),
                DartType::Future(_) => None,
            }
        }
        "call_expression" => {
            if depth == 0 {
                return None;
            }
            let func = dart_unwrap_transparent(expr.child_by_field_name("function")?);
            match func.kind() {
                "identifier" => {
                    let fname = text(func, source);
                    if let Some(owner) = enclosing_dart_type(context, source)
                        && let Some(ret) = ctx.env.lookup_method(&owner, fname)
                    {
                        return Some(ret);
                    }
                    if matches!(
                        dart_binding_type(context, fname, ctx, 0),
                        BindingLookup::NotBound
                    ) {
                        if let Some(ret) = ctx.env.fn_returns.get(fname).and_then(|o| o.clone()) {
                            return Some(ret);
                        }
                        if is_upper_ident(fname) && !dart_is_builtin_type(fname) {
                            return Some(DartType::Named(fname.to_owned()));
                        }
                    }
                    None
                }
                "member_expression" | "null_aware_member_expression" => {
                    let obj = func.child_by_field_name("object")?;
                    let method = text(func.child_by_field_name("property")?, source);
                    let recv_ty = dart_expr_type(obj, context, ctx, depth - 1)?;
                    match recv_ty {
                        DartType::Collection(inner) => match method {
                            "where" | "toList" | "toSet" | "take" | "skip" | "takeWhile"
                            | "skipWhile" | "followedBy" | "sublist" => {
                                Some(DartType::Collection(inner))
                            }
                            "elementAt" | "firstWhere" | "lastWhere" | "singleWhere"
                            | "removeLast" | "removeAt" => Some(*inner),
                            _ => None,
                        },
                        DartType::Named(owner) => ctx.env.lookup_method(&owner, method),
                        DartType::Future(_) => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn dart_receiver_type(name_node: Node<'_>, ctx: DartCtx<'_>) -> Option<String> {
    let parent = name_node.parent()?;
    if parent.kind() == "cascade_call_expression"
        && parent.child_by_field_name("property") == Some(name_node)
    {
        let section = parent.parent().filter(|n| n.kind() == "cascade_section")?;
        let cascade = section.parent().filter(|n| n.kind() == "cascade")?;
        let target = cascade.named_child(0)?;
        return dart_expr_type(target, cascade, ctx, MAX_RECEIVER_DEPTH)?
            .as_named()
            .map(str::to_owned);
    }
    if !matches!(
        parent.kind(),
        "member_expression" | "null_aware_member_expression"
    ) || parent.child_by_field_name("property") != Some(name_node)
    {
        return None;
    }
    let call = parent
        .parent()
        .filter(|n| {
            n.kind() == "call_expression" && n.child_by_field_name("function") == Some(parent)
        })
        .unwrap_or(parent);
    let obj = parent.child_by_field_name("object")?;
    let method_name = text(name_node, ctx.source);
    let ty = dart_expr_type(obj, call, ctx, MAX_RECEIVER_DEPTH)?;
    let unwrapped = match ty {
        DartType::Future(inner)
            if dart_is_directly_awaited(call) && !dart_is_future_builtin_method(method_name) =>
        {
            *inner
        }
        other => other,
    };
    unwrapped.as_named().map(str::to_owned)
}

// ---------------------------------------------------------------------------
// C / C++ receiver & out-of-line method resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum CppType {
    /// Concrete value or reference (`OrderService`, `OrderService&`, `const OrderService&`).
    Value(String),
    /// Raw pointer (`OrderService*`, `const OrderService*`).
    Pointer(Box<CppType>),
    /// Smart pointer (`std::unique_ptr<T>`, `std::shared_ptr<T>`, `observer_ptr<T>`).
    /// `->` accesses `T`, `.get()` yields `Pointer(T)`, `*x` yields `T`.
    SmartPtr(Box<CppType>),
    /// `std::optional<T>`: `->` accesses `T`, `.value()` / `.value_or()` / `*x` yields `T`.
    Optional(Box<CppType>),
    /// `std::weak_ptr<T>`: `.lock()` yields `SmartPtr(T)`.
    WeakPtr(Box<CppType>),
    /// `std::reference_wrapper<T>`: `.get()` yields `T`.
    RefWrapper(Box<CppType>),
    /// Sequence/set container (`vector<T>`, `array<T, N>`, `deque<T>`, `list<T>`, `span<T>`, `set<T>`).
    Collection(Box<CppType>),
    /// Associative map (`map<K, V>`, `unordered_map<K, V>`).
    Map(Box<CppType>),
}

impl CppType {
    /// Unwraps the target type name for `.` (`is_arrow == false`) or `->` (`is_arrow == true`).
    /// Deliberately returns `None` for `.` on pointers/smart pointers/optionals/weak_ptrs so
    /// wrapper calls like `svc.reset()`, `svc.get()`, `opt.has_value()`, `wp.expired()` never
    /// falsely link to methods on `T`.
    fn member_owner(&self, is_arrow: bool) -> Option<&str> {
        if is_arrow {
            match self {
                Self::Pointer(inner) | Self::SmartPtr(inner) | Self::Optional(inner) => {
                    match inner.as_ref() {
                        Self::Value(name) => Some(name.as_str()),
                        _ => None,
                    }
                }
                _ => None,
            }
        } else {
            match self {
                Self::Value(name) => Some(name.as_str()),
                _ => None,
            }
        }
    }

    fn deref_once(&self) -> Option<Self> {
        match self {
            Self::Pointer(inner) | Self::SmartPtr(inner) | Self::Optional(inner) => {
                Some((**inner).clone())
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct CppFileEnv {
    types: HashSet<String>,
    aliases: HashMap<String, Option<CppType>>,
    superclass: HashMap<String, Option<String>>,
    fn_returns: HashMap<String, Option<CppType>>,
    method_returns: HashMap<(String, String), Option<CppType>>,
    class_fields: HashMap<(String, String), Option<CppType>>,
    global_vars: HashMap<String, Option<CppType>>,
}

#[derive(Clone, Copy)]
struct CppCtx<'a> {
    source: &'a str,
    env: &'a CppFileEnv,
}

fn cpp_is_builtin_or_std_value(name: &str) -> bool {
    matches!(
        name,
        "void"
            | "bool"
            | "char"
            | "signed"
            | "unsigned"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "auto"
            | "wchar_t"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "size_t"
            | "ssize_t"
            | "ptrdiff_t"
            | "intptr_t"
            | "uintptr_t"
            | "int8_t"
            | "int16_t"
            | "int32_t"
            | "int64_t"
            | "uint8_t"
            | "uint16_t"
            | "uint32_t"
            | "uint64_t"
            | "nullptr_t"
            | "string"
            | "wstring"
            | "u16string"
            | "u32string"
            | "string_view"
            | "ostream"
            | "istream"
            | "iostream"
            | "stringstream"
            | "ostringstream"
            | "istringstream"
            | "ifstream"
            | "ofstream"
            | "fstream"
            | "function"
            | "tuple"
            | "pair"
            | "variant"
            | "any"
            | "mutex"
            | "recursive_mutex"
            | "shared_mutex"
            | "lock_guard"
            | "unique_lock"
            | "scoped_lock"
            | "thread"
            | "jthread"
            | "atomic"
            | "future"
            | "promise"
            | "exception"
            | "runtime_error"
            | "logic_error"
            | "invalid_argument"
            | "out_of_range"
            | "error_code"
            | "filesystem"
            | "path"
            | "FILE"
    )
}

fn cpp_scope_segment<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    match node.kind() {
        "namespace_identifier" | "type_identifier" | "identifier" | "field_identifier" => {
            let s = text(node, source);
            (!s.is_empty()).then_some(s)
        }
        "template_type" => node
            .child_by_field_name("name")
            .and_then(|n| cpp_scope_segment(n, source)),
        _ => None,
    }
}

/// Collects the scope segments of a C++ `qualified_identifier` before its leaf
/// name, stripping template arguments (e.g., `ns::Box<T>::push` -> `["ns", "Box"]`).
fn cpp_collect_qi_scopes<'a>(mut qi: Node<'_>, source: &'a str, out: &mut Vec<&'a str>) {
    for _ in 0..8 {
        if qi.kind() != "qualified_identifier" {
            break;
        }
        if let Some(scope) = qi.child_by_field_name("scope")
            && let Some(seg) = cpp_scope_segment(scope, source)
        {
            out.push(seg);
        }
        let Some(next) = qi.child_by_field_name("name") else {
            break;
        };
        qi = next;
    }
}

/// Extracts the full `::`-joined owner path from an out-of-line C++
/// `function_declarator` whose declarator is a `qualified_identifier`
/// (e.g., `void ns::OrderService::create()` -> `Some("ns::OrderService")`).
fn cpp_qualified_owner(func_decl: Node<'_>, source: &str) -> Option<String> {
    if func_decl.kind() != "function_declarator" {
        return None;
    }
    let inner = func_decl.child_by_field_name("declarator")?;
    if inner.kind() != "qualified_identifier" {
        return None;
    }
    let mut scopes = Vec::new();
    cpp_collect_qi_scopes(inner, source, &mut scopes);
    (!scopes.is_empty()).then(|| scopes.join("::"))
}

/// Extracts the innermost class/struct owner from a C++ `function_definition`
/// declarator (e.g., `void ns::OrderService::create()` -> `Some("OrderService")`).
fn cpp_func_def_owner_class(func_def: Node<'_>, source: &str) -> Option<String> {
    let mut decl = func_def.child_by_field_name("declarator")?;
    for _ in 0..8 {
        match decl.kind() {
            "pointer_declarator" | "parenthesized_declarator" | "attributed_declarator" => {
                decl = decl.child_by_field_name("declarator")?;
            }
            "reference_declarator" => decl = decl.named_child(0)?,
            "function_declarator" => {
                let inner = decl.child_by_field_name("declarator")?;
                if inner.kind() != "qualified_identifier" {
                    return None;
                }
                let mut scopes = Vec::new();
                cpp_collect_qi_scopes(inner, source, &mut scopes);
                return scopes.last().map(|s| (*s).to_owned());
            }
            _ => return None,
        }
    }
    None
}

/// Extracts the enclosing C++ class/struct name for a node inside a class body
/// or inside an out-of-line `Class::method` / `ns::Class::method` definition.
fn enclosing_cpp_class(from: Node<'_>, source: &str) -> Option<String> {
    let mut node = from;
    while let Some(anc) = node.parent() {
        match anc.kind() {
            "class_specifier" | "struct_specifier" => {
                let name = anc.child_by_field_name("name")?;
                return cpp_scope_segment(name, source).map(str::to_owned);
            }
            "function_definition" => {
                if let Some(owner) = cpp_func_def_owner_class(anc, source) {
                    return Some(owner);
                }
            }
            _ => {}
        }
        node = anc;
    }
    None
}

/// Drops pure in-class C++ method prototype `field_declaration`s when the exact
/// same file also defines an unambiguous out-of-line `Class::method`
/// `function_definition` with the same owner and name, keeping `by_path` unique.
fn cpp_drop_redundant_prototypes(definitions: &mut Vec<RawDef<'_>>, source: &str) {
    let mut impl_counts: HashMap<(String, String), usize> = HashMap::new();
    let mut proto_counts: HashMap<(String, String), usize> = HashMap::new();
    let mut proto_keys: Vec<Option<(String, String)>> = vec![None; definitions.len()];

    for (idx, tag) in definitions.iter().enumerate() {
        if tag.node.kind() != "function_declarator" {
            continue;
        }
        let extent = declaration_extent(tag.node, tag.name_node);
        if extent.kind() == "function_definition" {
            if let Some(owner) = cpp_qualified_owner(tag.node, source) {
                *impl_counts.entry((owner, tag.name.to_owned())).or_insert(0) += 1;
            }
        } else if extent.kind() == "field_declaration" {
            let mut owners = Vec::new();
            let mut cur = extent;
            while let Some(parent) = cur.parent() {
                if matches!(parent.kind(), "class_specifier" | "struct_specifier")
                    && let Some(name) = parent
                        .child_by_field_name("name")
                        .and_then(|n| cpp_scope_segment(n, source))
                {
                    owners.push(name);
                }
                cur = parent;
            }
            if !owners.is_empty() {
                owners.reverse();
                let key = (owners.join("::"), tag.name.to_owned());
                *proto_counts.entry(key.clone()).or_insert(0) += 1;
                proto_keys[idx] = Some(key);
            }
        }
    }

    if impl_counts.is_empty() || proto_counts.is_empty() {
        return;
    }
    let mut keep = Vec::with_capacity(definitions.len());
    for (idx, tag) in definitions.drain(..).enumerate() {
        let drop = proto_keys[idx].as_ref().is_some_and(|key| {
            proto_counts.get(key) == Some(&1) && impl_counts.get(key) == Some(&1)
        });
        if !drop {
            keep.push(tag);
        }
    }
    *definitions = keep;
}

/// Collects template type parameter names (`T`, `U`, ...) from any enclosing
/// `template_declaration` so generic parameters are never mistaken for concrete classes.
fn cpp_enclosing_template_params(from: Node<'_>, source: &str) -> HashSet<String> {
    let mut params = HashSet::new();
    let mut cur = Some(from);
    while let Some(node) = cur {
        if node.kind() == "template_declaration"
            && let Some(list) = node.child_by_field_name("parameters")
        {
            let mut lcur = list.walk();
            for item in list.named_children(&mut lcur) {
                match item.kind() {
                    "type_parameter_declaration"
                    | "optional_type_parameter_declaration"
                    | "variadic_type_parameter_declaration" => {
                        let mut icur = item.walk();
                        for ch in item.named_children(&mut icur) {
                            if ch.kind() == "type_identifier" {
                                params.insert(text(ch, source).to_owned());
                                break;
                            }
                        }
                    }
                    "template_template_parameter_declaration" => {
                        if let Some(name) = item.child_by_field_name("name") {
                            params.insert(text(name, source).to_owned());
                        }
                    }
                    _ => {}
                }
            }
        }
        cur = node.parent();
    }
    params
}

/// Extracts `(declarator_name, pointer_depth, is_array, initializer_expr)` from
/// a C/C++ declarator node. Returns `None` if it is a `function_declarator`.
fn cpp_parse_declarator<'a>(
    mut node: Node<'a>,
    source: &'a str,
) -> Option<(&'a str, u8, bool, Option<Node<'a>>)> {
    let mut ptr_depth = 0u8;
    let mut is_array = false;
    let mut init_val = None;
    for _ in 0..12 {
        match node.kind() {
            "init_declarator" => {
                init_val = node.child_by_field_name("value");
                node = node.child_by_field_name("declarator")?;
            }
            "pointer_declarator" => {
                ptr_depth = ptr_depth.saturating_add(1);
                node = node.child_by_field_name("declarator")?;
            }
            "reference_declarator" => {
                node = node.named_child(0)?;
            }
            "array_declarator" => {
                is_array = true;
                node = node.child_by_field_name("declarator")?;
            }
            "parenthesized_declarator" | "attributed_declarator" => {
                node = node
                    .child_by_field_name("declarator")
                    .or_else(|| node.named_child(0))?;
            }
            "function_declarator" => return None,
            "identifier" | "field_identifier" => {
                let name = text(node, source);
                return (!name.is_empty()).then_some((name, ptr_depth, is_array, init_val));
            }
            _ => return None,
        }
    }
    None
}

fn cpp_apply_declarator_wrappers(
    mut ty: CppType,
    ptr_depth: u8,
    is_array: bool,
) -> Option<CppType> {
    if is_array {
        ty = CppType::Collection(Box::new(ty));
    }
    for _ in 0..ptr_depth.min(4) {
        ty = CppType::Pointer(Box::new(ty));
    }
    Some(ty)
}

fn cpp_type_from_node(node: Node<'_>, source: &str, depth: u8) -> Option<CppType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "type_descriptor" => {
            let base = node.child_by_field_name("type")?;
            let mut ty = cpp_type_from_node(base, source, depth - 1)?;
            if let Some(mut decl) = node.child_by_field_name("declarator") {
                for _ in 0..8 {
                    match decl.kind() {
                        "abstract_pointer_declarator" => {
                            ty = CppType::Pointer(Box::new(ty));
                            match decl.child_by_field_name("declarator") {
                                Some(inner) => decl = inner,
                                None => break,
                            }
                        }
                        "abstract_array_declarator" => {
                            ty = CppType::Collection(Box::new(ty));
                            match decl.child_by_field_name("declarator") {
                                Some(inner) => decl = inner,
                                None => break,
                            }
                        }
                        "abstract_reference_declarator" | "abstract_parenthesized_declarator" => {
                            match decl.named_child(0) {
                                Some(inner) => decl = inner,
                                None => break,
                            }
                        }
                        _ => break,
                    }
                }
            }
            Some(ty)
        }
        "trailing_return_type" => cpp_type_from_node(node.named_child(0)?, source, depth - 1),
        "qualified_identifier" => {
            let inner = node.child_by_field_name("name")?;
            cpp_type_from_node(inner, source, depth - 1)
        }
        "template_type" => {
            let name_node = node.child_by_field_name("name")?;
            let name = cpp_scope_segment(name_node, source)?;
            let args_node = node.child_by_field_name("arguments");
            let mut args = Vec::new();
            if let Some(a) = args_node {
                let mut cur = a.walk();
                args.extend(a.named_children(&mut cur));
            }
            match name {
                "unique_ptr" | "shared_ptr" | "intrusive_ptr" | "observer_ptr" | "scoped_ptr"
                | "not_null" => {
                    let inner = cpp_type_from_node(*args.first()?, source, depth - 1)?;
                    Some(CppType::SmartPtr(Box::new(inner)))
                }
                "optional" => {
                    let inner = cpp_type_from_node(*args.first()?, source, depth - 1)?;
                    Some(CppType::Optional(Box::new(inner)))
                }
                "weak_ptr" => {
                    let inner = cpp_type_from_node(*args.first()?, source, depth - 1)?;
                    Some(CppType::WeakPtr(Box::new(inner)))
                }
                "reference_wrapper" => {
                    let inner = cpp_type_from_node(*args.first()?, source, depth - 1)?;
                    Some(CppType::RefWrapper(Box::new(inner)))
                }
                "vector" | "deque" | "list" | "forward_list" | "set" | "multiset"
                | "unordered_set" | "unordered_multiset" | "span" | "array"
                | "initializer_list" | "valarray" => {
                    let inner = cpp_type_from_node(*args.first()?, source, depth - 1)?;
                    Some(CppType::Collection(Box::new(inner)))
                }
                "map" | "multimap" | "unordered_map" | "unordered_multimap" => {
                    let val = cpp_type_from_node(*args.get(1)?, source, depth - 1)?;
                    Some(CppType::Map(Box::new(val)))
                }
                _ => (!cpp_is_builtin_or_std_value(name)).then(|| CppType::Value(name.to_owned())),
            }
        }
        "struct_specifier" | "class_specifier" | "union_specifier" | "enum_specifier" => {
            let name_node = node.child_by_field_name("name")?;
            let name = cpp_scope_segment(name_node, source)?;
            (!cpp_is_builtin_or_std_value(name)).then(|| CppType::Value(name.to_owned()))
        }
        "type_identifier" | "identifier" => {
            let name = text(node, source);
            (!name.is_empty() && !cpp_is_builtin_or_std_value(name))
                .then(|| CppType::Value(name.to_owned()))
        }
        _ => None,
    }
}

/// Extracts the return type of a C/C++ `function_definition` or function
/// `declaration` / `field_declaration`, handling pointer declarators
/// (`OrderService* get()`) and trailing return types (`auto get() -> OrderService*`).
fn cpp_function_return_type(
    decl_node: Node<'_>,
    func_declarator: Node<'_>,
    source: &str,
) -> Option<CppType> {
    let mut cur = func_declarator.walk();
    if let Some(trailing) = func_declarator
        .named_children(&mut cur)
        .find(|c| c.kind() == "trailing_return_type")
    {
        return cpp_type_from_node(trailing, source, MAX_TYPE_UNWRAP_DEPTH);
    }
    let ret_type_node = decl_node.child_by_field_name("type")?;
    let base = cpp_type_from_node(ret_type_node, source, MAX_TYPE_UNWRAP_DEPTH)?;
    let mut ptr_depth = 0u8;
    let mut up = func_declarator.parent();
    while let Some(p) = up {
        if p == decl_node {
            break;
        }
        if p.kind() == "pointer_declarator" {
            ptr_depth = ptr_depth.saturating_add(1);
        }
        up = p.parent();
    }
    cpp_apply_declarator_wrappers(base, ptr_depth, false)
}

fn cpp_find_function_declarator(mut node: Node<'_>) -> Option<Node<'_>> {
    for _ in 0..8 {
        match node.kind() {
            "function_declarator" => return Some(node),
            "pointer_declarator" | "parenthesized_declarator" | "attributed_declarator" => {
                node = node.child_by_field_name("declarator")?;
            }
            "reference_declarator" => node = node.named_child(0)?,
            _ => return None,
        }
    }
    None
}

impl CppFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();

        // Pass 1: types, aliases, single base classes, fields, methods, top-level fns and globals.
        walk(root, |node| match node.kind() {
            "class_specifier" | "struct_specifier" => {
                let Some(owner) = node
                    .child_by_field_name("name")
                    .and_then(|n| cpp_scope_segment(n, source))
                else {
                    return;
                };
                env.types.insert(owner.to_owned());
                // Collect single unambiguous base class.
                let mut ccur = node.walk();
                if let Some(bases) = node
                    .named_children(&mut ccur)
                    .find(|c| c.kind() == "base_class_clause")
                {
                    let mut bcur = bases.walk();
                    let mut found = Vec::new();
                    for item in bases.named_children(&mut bcur) {
                        if matches!(
                            item.kind(),
                            "type_identifier" | "template_type" | "qualified_identifier"
                        ) && let Some(CppType::Value(bname)) =
                            cpp_type_from_node(item, source, MAX_TYPE_UNWRAP_DEPTH)
                        {
                            found.push(bname);
                        }
                    }
                    if found.len() == 1 {
                        insert_unique(&mut env.superclass, owner.to_owned(), found.pop().unwrap());
                    }
                }
                if let Some(body) = node.child_by_field_name("body") {
                    env.collect_class_body(owner, body, source);
                }
            }
            "alias_declaration" => {
                if let Some(name) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                    && let Some(ty) = node
                        .child_by_field_name("type")
                        .and_then(|t| cpp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                {
                    env.types.insert(name.to_owned());
                    insert_unique(&mut env.aliases, name.to_owned(), ty);
                }
            }
            "type_definition" => {
                let Some(base_ty) = node
                    .child_by_field_name("type")
                    .and_then(|t| cpp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                else {
                    return;
                };
                let mut dcur = node.walk();
                for decl in node.children_by_field_name("declarator", &mut dcur) {
                    let (mut cur, mut ptr_depth) = (decl, 0u8);
                    for _ in 0..6 {
                        match cur.kind() {
                            "pointer_declarator" => {
                                ptr_depth = ptr_depth.saturating_add(1);
                                let Some(next) = cur.child_by_field_name("declarator") else {
                                    break;
                                };
                                cur = next;
                            }
                            "type_identifier" | "identifier" => {
                                let name = text(cur, source);
                                if !name.is_empty()
                                    && let Some(full) = cpp_apply_declarator_wrappers(
                                        base_ty.clone(),
                                        ptr_depth,
                                        false,
                                    )
                                {
                                    env.types.insert(name.to_owned());
                                    if full != CppType::Value(name.to_owned()) {
                                        insert_unique(&mut env.aliases, name.to_owned(), full);
                                    }
                                }
                                break;
                            }
                            _ => break,
                        }
                    }
                }
            }
            "function_definition" => {
                let Some(raw_decl) = node.child_by_field_name("declarator") else {
                    return;
                };
                let Some(fdecl) = cpp_find_function_declarator(raw_decl) else {
                    return;
                };
                let Some(ret) = cpp_function_return_type(node, fdecl, source) else {
                    return;
                };
                let Some(inner) = fdecl.child_by_field_name("declarator") else {
                    return;
                };
                if let Some(owner) = cpp_func_def_owner_class(node, source) {
                    if let Some(mname) = cpp_leaf_decl_name(inner, source) {
                        insert_unique(&mut env.method_returns, (owner, mname.to_owned()), ret);
                    }
                } else if node
                    .parent()
                    .is_none_or(|p| p.kind() != "field_declaration_list")
                    && inner.kind() == "identifier"
                {
                    insert_unique(&mut env.fn_returns, text(inner, source).to_owned(), ret);
                }
            }
            "declaration" => {
                // Top-level or namespace-level function prototypes and global variables.
                if !node
                    .parent()
                    .is_some_and(|p| matches!(p.kind(), "translation_unit" | "declaration_list"))
                {
                    return;
                }
                let base_ty = node
                    .child_by_field_name("type")
                    .and_then(|t| cpp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
                let mut dcur = node.walk();
                for decl in node.children_by_field_name("declarator", &mut dcur) {
                    if let Some(fdecl) = cpp_find_function_declarator(decl) {
                        if let Some(ret) = cpp_function_return_type(node, fdecl, source)
                            && let Some(inner) = fdecl.child_by_field_name("declarator")
                            && inner.kind() == "identifier"
                        {
                            insert_unique(&mut env.fn_returns, text(inner, source).to_owned(), ret);
                        }
                    } else if let Some((vname, ptr_depth, is_array, init_val)) =
                        cpp_parse_declarator(decl, source)
                    {
                        let ty = base_ty
                            .clone()
                            .and_then(|b| cpp_apply_declarator_wrappers(b, ptr_depth, is_array))
                            .or_else(|| init_val.and_then(|v| cpp_simple_value_type(v, source)));
                        if let Some(ty) = ty {
                            insert_unique(&mut env.global_vars, vname.to_owned(), ty);
                        }
                    }
                }
            }
            _ => {}
        });

        env
    }

    fn collect_class_body(&mut self, owner: &str, body: Node<'_>, source: &str) {
        let mut cur = body.walk();
        for item in body.named_children(&mut cur) {
            match item.kind() {
                "field_declaration" => {
                    let base_ty = item
                        .child_by_field_name("type")
                        .and_then(|t| cpp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH));
                    let mut dcur = item.walk();
                    for decl in item.children_by_field_name("declarator", &mut dcur) {
                        if let Some(fdecl) = cpp_find_function_declarator(decl) {
                            if let Some(ret) = cpp_function_return_type(item, fdecl, source)
                                && let Some(inner) = fdecl.child_by_field_name("declarator")
                                && let Some(mname) = cpp_leaf_decl_name(inner, source)
                            {
                                insert_unique(
                                    &mut self.method_returns,
                                    (owner.to_owned(), mname.to_owned()),
                                    ret,
                                );
                            }
                        } else if let Some((fname, ptr_depth, is_array, _)) =
                            cpp_parse_declarator(decl, source)
                            && let Some(ty) = base_ty
                                .clone()
                                .and_then(|b| cpp_apply_declarator_wrappers(b, ptr_depth, is_array))
                        {
                            insert_unique(
                                &mut self.class_fields,
                                (owner.to_owned(), fname.to_owned()),
                                ty,
                            );
                        }
                    }
                }
                "function_definition" => {
                    if let Some(raw_decl) = item.child_by_field_name("declarator")
                        && let Some(fdecl) = cpp_find_function_declarator(raw_decl)
                        && let Some(ret) = cpp_function_return_type(item, fdecl, source)
                        && let Some(inner) = fdecl.child_by_field_name("declarator")
                        && let Some(mname) = cpp_leaf_decl_name(inner, source)
                    {
                        insert_unique(
                            &mut self.method_returns,
                            (owner.to_owned(), mname.to_owned()),
                            ret,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn peel_aliases(&self, ty: CppType) -> CppType {
        let mut cur = ty;
        for _ in 0..4 {
            match cur {
                CppType::Value(ref name) => {
                    if let Some(Some(aliased)) = self.aliases.get(name) {
                        cur = aliased.clone();
                    } else {
                        break;
                    }
                }
                CppType::Pointer(inner) => {
                    return CppType::Pointer(Box::new(self.peel_aliases(*inner)));
                }
                CppType::SmartPtr(inner) => {
                    return CppType::SmartPtr(Box::new(self.peel_aliases(*inner)));
                }
                CppType::Optional(inner) => {
                    return CppType::Optional(Box::new(self.peel_aliases(*inner)));
                }
                CppType::WeakPtr(inner) => {
                    return CppType::WeakPtr(Box::new(self.peel_aliases(*inner)));
                }
                CppType::RefWrapper(inner) => {
                    return CppType::RefWrapper(Box::new(self.peel_aliases(*inner)));
                }
                CppType::Collection(inner) => {
                    return CppType::Collection(Box::new(self.peel_aliases(*inner)));
                }
                CppType::Map(inner) => return CppType::Map(Box::new(self.peel_aliases(*inner))),
            }
        }
        cur
    }

    fn lookup_field(&self, owner: &str, field: &str) -> Option<CppType> {
        let mut cur = owner;
        let mut seen = HashSet::new();
        for _ in 0..MAX_TYPE_UNWRAP_DEPTH {
            if !seen.insert(cur) {
                return None;
            }
            if let Some(entry) = self.class_fields.get(&(cur.to_owned(), field.to_owned())) {
                return entry.clone().map(|t| self.peel_aliases(t));
            }
            cur = self.superclass.get(cur)?.as_deref()?;
        }
        None
    }

    fn lookup_method(&self, owner: &str, method: &str) -> Option<CppType> {
        let mut cur = owner;
        let mut seen = HashSet::new();
        for _ in 0..MAX_TYPE_UNWRAP_DEPTH {
            if !seen.insert(cur) {
                return None;
            }
            if let Some(entry) = self
                .method_returns
                .get(&(cur.to_owned(), method.to_owned()))
            {
                return entry.clone().map(|t| self.peel_aliases(t));
            }
            cur = self.superclass.get(cur)?.as_deref()?;
        }
        None
    }
}

fn cpp_leaf_decl_name<'a>(mut node: Node<'_>, source: &'a str) -> Option<&'a str> {
    for _ in 0..8 {
        match node.kind() {
            "identifier" | "field_identifier" => {
                let s = text(node, source);
                return (!s.is_empty()).then_some(s);
            }
            "qualified_identifier" => node = node.child_by_field_name("name")?,
            _ => return None,
        }
    }
    None
}

fn cpp_unwrap_parens(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        if node.kind() == "parenthesized_expression"
            && let Some(inner) = node.named_child(0)
        {
            node = inner;
        } else {
            break;
        }
    }
    node
}

/// Non-recursive type inference for C++ factory/constructor/cast expressions:
/// `new OrderService()`, `std::make_unique<OrderService>(...)`,
/// `std::make_shared<OrderService>(...)`, `std::make_optional<OrderService>(...)`,
/// `static_cast<OrderService*>(x)`, `(OrderService*)x`, `OrderService{}`, `OrderService()`.
fn cpp_simple_value_type(value: Node<'_>, source: &str) -> Option<CppType> {
    let value = cpp_unwrap_parens(value);
    match value.kind() {
        "new_expression" => {
            let ty = cpp_type_from_node(
                value.child_by_field_name("type")?,
                source,
                MAX_TYPE_UNWRAP_DEPTH,
            )?;
            Some(CppType::Pointer(Box::new(ty)))
        }
        "cast_expression" => cpp_type_from_node(
            value.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "compound_literal_expression" => cpp_type_from_node(
            value.child_by_field_name("type")?,
            source,
            MAX_TYPE_UNWRAP_DEPTH,
        ),
        "call_expression" => cpp_factory_or_cast_call_type(value, source),
        _ => None,
    }
}

/// Extracts a C++ type from `make_unique<T>`, `make_shared<T>`, `make_optional<T>`,
/// `static_cast<T>`, `dynamic_cast<T>`, `const_cast<T>`, `reinterpret_cast<T>`,
/// `static_pointer_cast<T>`, `dynamic_pointer_cast<T>`, `std::shared_ptr<T>(...)`,
/// or `OrderService(...)`.
fn cpp_factory_or_cast_call_type(call: Node<'_>, source: &str) -> Option<CppType> {
    let mut func = cpp_unwrap_parens(call.child_by_field_name("function")?);
    while func.kind() == "qualified_identifier" {
        func = func.child_by_field_name("name")?;
    }
    match func.kind() {
        "template_function" => {
            let name = text(func.child_by_field_name("name")?, source);
            let first_arg = func
                .child_by_field_name("arguments")
                .and_then(|a| a.named_child(0))?;
            let inner = cpp_type_from_node(first_arg, source, MAX_TYPE_UNWRAP_DEPTH)?;
            match name {
                "make_unique"
                | "make_shared"
                | "allocate_shared"
                | "static_pointer_cast"
                | "dynamic_pointer_cast"
                | "const_pointer_cast"
                | "reinterpret_pointer_cast" => Some(CppType::SmartPtr(Box::new(inner))),
                "make_optional" => Some(CppType::Optional(Box::new(inner))),
                "static_cast" | "dynamic_cast" | "const_cast" | "reinterpret_cast" => Some(inner),
                _ => None,
            }
        }
        "template_type" => cpp_type_from_node(func, source, MAX_TYPE_UNWRAP_DEPTH),
        "identifier" | "type_identifier" => {
            let name = text(func, source);
            (is_upper_ident(name) && !cpp_is_builtin_or_std_value(name))
                .then(|| CppType::Value(name.to_owned()))
        }
        _ => None,
    }
}

fn cpp_lookup_decl_in_stmt(
    stmt: Node<'_>,
    name: &str,
    ctx: CppCtx<'_>,
    depth: u8,
) -> Option<BindingLookup<CppType>> {
    if stmt.kind() != "declaration" {
        return None;
    }
    let source = ctx.source;
    let type_node = stmt.child_by_field_name("type")?;
    let is_auto = type_node.kind() == "placeholder_type_specifier";
    let base_ty = (!is_auto)
        .then(|| cpp_type_from_node(type_node, source, MAX_TYPE_UNWRAP_DEPTH))
        .flatten();
    let mut dcur = stmt.walk();
    for decl in stmt.children_by_field_name("declarator", &mut dcur) {
        if let Some((vname, ptr_depth, is_array, init_val)) = cpp_parse_declarator(decl, source)
            && vname == name
        {
            // In C++ `if (auto x = expr)` condition_clause declarations, `value` lives on `declaration`.
            let init_val = init_val.or_else(|| stmt.child_by_field_name("value"));
            let ty = if let Some(b) = base_ty.clone() {
                cpp_apply_declarator_wrappers(b, ptr_depth, is_array)
            } else if is_auto {
                init_val.and_then(|val| {
                    let inferred = if depth > 0 {
                        cpp_expr_type(val, stmt, ctx, depth - 1)
                    } else {
                        cpp_simple_value_type(val, source)
                    }?;
                    Some(match inferred {
                        CppType::Pointer(_) | CppType::SmartPtr(_) | CppType::Optional(_)
                            if ptr_depth > 0 =>
                        {
                            inferred
                        }
                        other => cpp_apply_declarator_wrappers(other, ptr_depth, is_array)?,
                    })
                })
            } else {
                None
            };
            return Some(match ty {
                Some(t) => BindingLookup::Typed(ctx.env.peel_aliases(t)),
                None => BindingLookup::UntypedLocal,
            });
        }
    }
    None
}

fn cpp_lookup_param_list(
    params: Node<'_>,
    name: &str,
    ctx: CppCtx<'_>,
) -> Option<BindingLookup<CppType>> {
    let source = ctx.source;
    let mut pcur = params.walk();
    for param in params.named_children(&mut pcur) {
        if !matches!(
            param.kind(),
            "parameter_declaration" | "optional_parameter_declaration"
        ) {
            continue;
        }
        let Some(decl) = param.child_by_field_name("declarator") else {
            continue;
        };
        let Some((pname, ptr_depth, is_array, _)) = cpp_parse_declarator(decl, source) else {
            continue;
        };
        if pname != name {
            continue;
        }
        let ty = param
            .child_by_field_name("type")
            .and_then(|t| cpp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
            .and_then(|b| cpp_apply_declarator_wrappers(b, ptr_depth, is_array))
            .map(|t| ctx.env.peel_aliases(t));
        return Some(match ty {
            Some(t) => BindingLookup::Typed(t),
            None => BindingLookup::UntypedLocal,
        });
    }
    None
}

fn cpp_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: CppCtx<'_>,
    depth: u8,
) -> BindingLookup<CppType> {
    let source = ctx.source;
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "compound_statement" => {
                let mut cur = scope.walk();
                let mut matched = None;
                for stmt in scope.named_children(&mut cur) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if let Some(res) = cpp_lookup_decl_in_stmt(stmt, name, ctx, depth) {
                        matched = Some(res);
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "if_statement" | "while_statement" | "switch_statement" => {
                if let Some(cond) = scope.child_by_field_name("condition")
                    && cond.kind() == "condition_clause"
                {
                    if let Some(init) = cond.child_by_field_name("initializer")
                        && init != child
                        && let Some(res) = cpp_lookup_decl_in_stmt(init, name, ctx, depth)
                    {
                        return res;
                    }
                    if cond != child
                        && let Some(val) = cond.child_by_field_name("value")
                        && let Some(res) = cpp_lookup_decl_in_stmt(val, name, ctx, depth)
                    {
                        return res;
                    }
                }
            }
            "for_statement" => {
                if let Some(init) = scope.child_by_field_name("initializer")
                    && init != child
                    && let Some(res) = cpp_lookup_decl_in_stmt(init, name, ctx, depth)
                {
                    return res;
                }
            }
            "for_range_loop" => {
                if scope.child_by_field_name("right") != Some(child)
                    && let Some(decl) = scope.child_by_field_name("declarator")
                    && let Some((vname, ptr_depth, is_array, _)) =
                        cpp_parse_declarator(decl, source)
                    && vname == name
                {
                    let type_node = scope.child_by_field_name("type");
                    let is_auto =
                        type_node.is_some_and(|t| t.kind() == "placeholder_type_specifier");
                    let ty = if is_auto {
                        (depth > 0)
                            .then(|| {
                                let rhs = scope.child_by_field_name("right")?;
                                match cpp_expr_type(rhs, scope, ctx, depth - 1)? {
                                    CppType::Collection(inner) => Some(*inner),
                                    _ => None,
                                }
                            })
                            .flatten()
                    } else {
                        type_node
                            .and_then(|t| cpp_type_from_node(t, source, MAX_TYPE_UNWRAP_DEPTH))
                            .and_then(|b| cpp_apply_declarator_wrappers(b, ptr_depth, is_array))
                    }
                    .map(|t| ctx.env.peel_aliases(t));
                    return match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
                if let Some(init) = scope.child_by_field_name("initializer")
                    && init != child
                    && let Some(res) = cpp_lookup_decl_in_stmt(init, name, ctx, depth)
                {
                    return res;
                }
            }
            "catch_clause" => {
                if let Some(params) = scope.child_by_field_name("parameters")
                    && params != child
                    && let Some(res) = cpp_lookup_param_list(params, name, ctx)
                {
                    return res;
                }
            }
            "function_definition" => {
                if let Some(raw_decl) = scope.child_by_field_name("declarator")
                    && raw_decl != child
                    && let Some(fdecl) = cpp_find_function_declarator(raw_decl)
                    && let Some(params) = fdecl.child_by_field_name("parameters")
                    && let Some(res) = cpp_lookup_param_list(params, name, ctx)
                {
                    return res;
                }
                if let Some(owner) = cpp_func_def_owner_class(scope, source)
                    && let Some(ty) = ctx.env.lookup_field(&owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            "lambda_expression" => {
                if let Some(decl) = scope.child_by_field_name("declarator")
                    && decl != child
                    && let Some(params) = decl.child_by_field_name("parameters")
                    && let Some(res) = cpp_lookup_param_list(params, name, ctx)
                {
                    return res;
                }
            }
            "class_specifier" | "struct_specifier" => {
                if let Some(owner) = scope
                    .child_by_field_name("name")
                    .and_then(|n| cpp_scope_segment(n, source))
                    && let Some(ty) = ctx.env.lookup_field(owner, name)
                {
                    return BindingLookup::Typed(ty);
                }
            }
            _ => {}
        }
        child = scope;
    }
    if let Some(Some(ty)) = ctx.env.global_vars.get(name) {
        return BindingLookup::Typed(ctx.env.peel_aliases(ty.clone()));
    }
    BindingLookup::NotBound
}

fn cpp_expr_type(expr: Node<'_>, context: Node<'_>, ctx: CppCtx<'_>, depth: u8) -> Option<CppType> {
    let expr = cpp_unwrap_parens(expr);
    let source = ctx.source;
    match expr.kind() {
        "this" => enclosing_cpp_class(context, source)
            .map(|c| CppType::Pointer(Box::new(CppType::Value(c)))),
        "new_expression" | "cast_expression" | "compound_literal_expression" => {
            cpp_simple_value_type(expr, source).map(|t| ctx.env.peel_aliases(t))
        }
        "pointer_expression" => {
            if depth == 0 {
                return None;
            }
            let op = expr
                .child_by_field_name("operator")
                .map(|o| text(o, source))?;
            let arg = expr.child_by_field_name("argument")?;
            let inner = cpp_expr_type(arg, context, ctx, depth - 1)?;
            match op {
                "*" => inner.deref_once(),
                "&" => Some(CppType::Pointer(Box::new(inner))),
                _ => None,
            }
        }
        "identifier" => {
            let name = text(expr, source);
            match cpp_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal | BindingLookup::NotBound => None,
            }
        }
        "subscript_expression" => {
            if depth == 0 {
                return None;
            }
            let arg = expr.child_by_field_name("argument")?;
            match cpp_expr_type(arg, context, ctx, depth - 1)? {
                CppType::Collection(inner) | CppType::Map(inner) | CppType::Pointer(inner) => {
                    Some(*inner)
                }
                _ => None,
            }
        }
        "field_expression" => {
            if depth == 0 {
                return None;
            }
            let arg = expr.child_by_field_name("argument")?;
            let field_node = expr.child_by_field_name("field")?;
            let field_name = cpp_leaf_decl_name(field_node, source)?;
            let is_arrow = expr
                .child_by_field_name("operator")
                .is_some_and(|op| text(op, source) == "->");
            let arg_ty = cpp_expr_type(arg, context, ctx, depth - 1)?;
            let owner = arg_ty.member_owner(is_arrow)?;
            ctx.env.lookup_field(owner, field_name)
        }
        "call_expression" => {
            if depth == 0 {
                return None;
            }
            let func = cpp_unwrap_parens(expr.child_by_field_name("function")?);
            // Passthrough `std::move(x)` and `std::forward<T>(x)`.
            let leaf_fn = match func.kind() {
                "identifier" => Some(text(func, source)),
                "template_function" => func.child_by_field_name("name").map(|n| text(n, source)),
                "qualified_identifier" => {
                    let mut n = func;
                    while n.kind() == "qualified_identifier" {
                        if let Some(next) = n.child_by_field_name("name") {
                            n = next;
                        } else {
                            break;
                        }
                    }
                    match n.kind() {
                        "identifier" => Some(text(n, source)),
                        "template_function" => {
                            n.child_by_field_name("name").map(|id| text(id, source))
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if matches!(leaf_fn, Some("move" | "forward"))
                && let Some(arg0) = expr
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
            {
                return cpp_expr_type(arg0, context, ctx, depth - 1);
            }
            if let Some(factory) = cpp_factory_or_cast_call_type(expr, source) {
                return Some(ctx.env.peel_aliases(factory));
            }
            match func.kind() {
                "identifier" => {
                    let fname = text(func, source);
                    if let Some(owner) = enclosing_cpp_class(context, source)
                        && let Some(ret) = ctx.env.lookup_method(&owner, fname)
                    {
                        return Some(ret);
                    }
                    if matches!(
                        cpp_binding_type(context, fname, ctx, 0),
                        BindingLookup::NotBound
                    ) {
                        return ctx
                            .env
                            .fn_returns
                            .get(fname)
                            .and_then(|o| o.clone())
                            .map(|t| ctx.env.peel_aliases(t));
                    }
                    None
                }
                "qualified_identifier" => {
                    let mut scopes = Vec::new();
                    cpp_collect_qi_scopes(func, source, &mut scopes);
                    let mname = cpp_leaf_decl_name(func, source)?;
                    if let Some(&scope) = scopes.last()
                        && let Some(ret) = ctx.env.lookup_method(scope, mname)
                    {
                        return Some(ret);
                    }
                    ctx.env
                        .fn_returns
                        .get(mname)
                        .and_then(|o| o.clone())
                        .map(|t| ctx.env.peel_aliases(t))
                }
                "field_expression" => {
                    let arg = func.child_by_field_name("argument")?;
                    let field_node = func.child_by_field_name("field")?;
                    let method_name = match field_node.kind() {
                        "field_identifier" => text(field_node, source),
                        "template_method" => text(field_node.child_by_field_name("name")?, source),
                        "qualified_identifier" => cpp_leaf_decl_name(field_node, source)?,
                        _ => return None,
                    };
                    let is_arrow = func
                        .child_by_field_name("operator")
                        .is_some_and(|op| text(op, source) == "->");
                    let recv_ty = cpp_expr_type(arg, context, ctx, depth - 1)?;
                    if !is_arrow {
                        match recv_ty {
                            CppType::SmartPtr(inner) if method_name == "get" => {
                                return Some(CppType::Pointer(inner));
                            }
                            CppType::Optional(inner)
                                if matches!(method_name, "value" | "value_or") =>
                            {
                                return Some(*inner);
                            }
                            CppType::WeakPtr(inner) if method_name == "lock" => {
                                return Some(CppType::SmartPtr(inner));
                            }
                            CppType::RefWrapper(inner) if method_name == "get" => {
                                return Some(*inner);
                            }
                            CppType::Collection(inner)
                                if matches!(method_name, "front" | "back" | "at") =>
                            {
                                return Some(*inner);
                            }
                            CppType::Map(inner) if method_name == "at" => {
                                return Some(*inner);
                            }
                            _ => {}
                        }
                    }
                    let owner = recv_ty.member_owner(is_arrow)?;
                    ctx.env.lookup_method(owner, method_name)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn cpp_receiver_type(name_node: Node<'_>, ctx: CppCtx<'_>) -> Option<String> {
    let source = ctx.source;
    let mut node = name_node;
    // Unwrap `template_method` (`svc->run<int>()`) or `template_function` (`ns::Class::run<int>()`).
    if let Some(p) = node.parent()
        && matches!(p.kind(), "template_method" | "template_function")
        && p.child_by_field_name("name") == Some(node)
    {
        node = p;
    }
    let parent = node.parent()?;
    match parent.kind() {
        "field_expression" if parent.child_by_field_name("field") == Some(node) => {
            let arg = parent.child_by_field_name("argument")?;
            let is_arrow = parent
                .child_by_field_name("operator")
                .is_some_and(|op| text(op, source) == "->");
            let call = parent
                .parent()
                .filter(|c| {
                    c.kind() == "call_expression"
                        && c.child_by_field_name("function") == Some(parent)
                })
                .unwrap_or(parent);
            let recv_ty = cpp_expr_type(arg, call, ctx, MAX_RECEIVER_DEPTH)?;
            let owner = recv_ty.member_owner(is_arrow)?;
            let tpl_params = cpp_enclosing_template_params(call, source);
            (!tpl_params.contains(owner)).then(|| owner.to_owned())
        }
        "qualified_identifier" if parent.child_by_field_name("name") == Some(node) => {
            let scope = parent.child_by_field_name("scope")?;
            let last = cpp_scope_segment(scope, source)?;
            let tpl_params = cpp_enclosing_template_params(parent, source);
            if tpl_params.contains(last) || cpp_is_builtin_or_std_value(last) {
                return None;
            }
            (is_upper_ident(last) || ctx.env.types.contains(last)).then(|| last.to_owned())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Zig import & receiver resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Eq, PartialEq)]
enum ZigType {
    Named(String),
    Slice(Box<ZigType>),
}

impl ZigType {
    fn as_named(&self) -> Option<&str> {
        match self {
            Self::Named(name) => Some(name.as_str()),
            Self::Slice(_) => None,
        }
    }
}

/// Extracts `(import_path, is_pub, optional_member_name)` from a Zig
/// `@import("...")` expression (or `@import("...").Member`).
fn zig_extract_import_expr<'a>(
    node: Node<'_>,
    source: &'a str,
) -> Option<(&'a str, Option<&'a str>)> {
    match node.kind() {
        "builtin_function" => {
            let mut cur = node.walk();
            let mut builtin_name = None;
            let mut args = None;
            for ch in node.named_children(&mut cur) {
                if ch.kind() == "builtin_identifier" {
                    builtin_name = Some(text(ch, source));
                } else if ch.kind() == "arguments" {
                    args = Some(ch);
                }
            }
            if builtin_name != Some("@import") {
                return None;
            }
            let arg0 = args?.named_child(0)?;
            if arg0.kind() != "string" {
                return None;
            }
            let path = literal(text(arg0, source))?;
            (!path.is_empty()).then_some((path, None))
        }
        "field_expression" => {
            let obj = node.child_by_field_name("object")?;
            let (path, None) = zig_extract_import_expr(obj, source)? else {
                return None;
            };
            let member = node
                .child_by_field_name("member")
                .map(|m| text(m, source))
                .filter(|m| !m.is_empty())?;
            Some((path, Some(member)))
        }
        _ => None,
    }
}

/// Finds the initializer expression (the child after `=`) of a Zig
/// `variable_declaration`.
fn zig_var_decl_parts<'a>(
    node: Node<'a>,
    source: &'a str,
) -> Option<(&'a str, Option<Node<'a>>, Option<Node<'a>>, bool)> {
    if node.kind() != "variable_declaration" {
        return None;
    }
    let mut name = None;
    let mut is_pub = false;
    let mut saw_eq = false;
    let mut init = None;
    let mut cur = node.walk();
    for ch in node.children(&mut cur) {
        if ch.kind() == "pub" {
            is_pub = true;
        } else if ch.kind() == "=" {
            saw_eq = true;
        } else if ch.is_named() {
            if !saw_eq && name.is_none() && ch.kind() == "identifier" {
                name = Some(text(ch, source));
            } else if saw_eq && init.is_none() {
                init = Some(ch);
            }
        }
    }
    let ty = node.child_by_field_name("type");
    Some((name?, ty, init, is_pub))
}

/// Whether a Zig `variable_declaration` is a pure `@import(...)` or
/// `@import(...).Member` module import statement.
fn zig_is_import_decl(node: Node<'_>, source: &str) -> bool {
    zig_var_decl_parts(node, source)
        .and_then(|(_, _, init, _)| init)
        .and_then(|init| zig_extract_import_expr(init, source))
        .is_some()
}

fn zig_is_this_call(node: Node<'_>, source: &str) -> bool {
    if node.kind() != "builtin_function" {
        return false;
    }
    let mut cur = node.walk();
    node.named_children(&mut cur)
        .find(|c| c.kind() == "builtin_identifier")
        .is_some_and(|b| text(b, source) == "@This")
}

fn zig_is_builtin_type_name(name: &str) -> bool {
    matches!(
        name,
        "bool"
            | "void"
            | "type"
            | "anyerror"
            | "anyopaque"
            | "anytype"
            | "noreturn"
            | "isize"
            | "usize"
            | "comptime_int"
            | "comptime_float"
            | "f16"
            | "f32"
            | "f64"
            | "f128"
            | "c_short"
            | "c_ushort"
            | "c_int"
            | "c_uint"
            | "c_long"
            | "c_ulong"
            | "c_longlong"
            | "c_ulonglong"
            | "c_longdouble"
    ) || ((name.starts_with('i') || name.starts_with('u'))
        && name.len() >= 2
        && name[1..].bytes().all(|b| b.is_ascii_digit()))
}

fn enclosing_zig_container(from: Node<'_>, source: &str) -> Option<String> {
    let mut cur = from;
    while let Some(parent) = cur.parent() {
        if matches!(
            parent.kind(),
            "struct_declaration" | "enum_declaration" | "union_declaration" | "opaque_declaration"
        ) && let Some(decl) = parent.parent()
            && decl.kind() == "variable_declaration"
            && let Some((name, _, _, _)) = zig_var_decl_parts(decl, source)
        {
            return Some(name.to_owned());
        }
        cur = parent;
    }
    None
}

#[derive(Default)]
struct ZigFileEnv {
    this_aliases: HashMap<String, HashSet<String>>,
    file_this_aliases: HashSet<String>,
    struct_fields: HashMap<(String, String), Option<ZigType>>,
    method_returns: HashMap<(String, String), Option<ZigType>>,
    fn_returns: HashMap<String, Option<ZigType>>,
    top_level_vars: HashMap<String, Option<ZigType>>,
}

#[derive(Clone, Copy)]
struct ZigCtx<'a> {
    source: &'a str,
    imported_qualifiers: &'a HashSet<String>,
    env: &'a ZigFileEnv,
}

impl ZigFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();

        // Pass 1: collect `const Self = @This();` aliases inside named containers and file-as-struct.
        walk(root, |node| {
            if node.kind() == "variable_declaration"
                && let Some((name, _, Some(init), _)) = zig_var_decl_parts(node, source)
                && zig_is_this_call(init, source)
            {
                if let Some(owner) = enclosing_zig_container(node, source) {
                    env.this_aliases
                        .entry(owner)
                        .or_default()
                        .insert(name.to_owned());
                } else {
                    env.file_this_aliases.insert(name.to_owned());
                }
            }
        });

        // Pass 2: collect struct fields, container method returns, top-level fn returns & vars.
        walk(root, |node| match node.kind() {
            "container_field" => {
                let Some(owner) = enclosing_zig_container(node, source) else {
                    return;
                };
                let Some(fname) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                if let Some(ty) = node.child_by_field_name("type").and_then(|t| {
                    zig_type_from_node(t, source, Some(&owner), &env, MAX_TYPE_UNWRAP_DEPTH)
                }) {
                    insert_unique(&mut env.struct_fields, (owner, fname.to_owned()), ty);
                }
            }
            "function_declaration" => {
                let Some(fname) = node
                    .child_by_field_name("name")
                    .map(|n| text(n, source))
                    .filter(|n| !n.is_empty())
                else {
                    return;
                };
                let owner = enclosing_zig_container(node, source);
                let Some(ret) = node.child_by_field_name("type").and_then(|t| {
                    zig_type_from_node(t, source, owner.as_deref(), &env, MAX_TYPE_UNWRAP_DEPTH)
                }) else {
                    return;
                };
                if let Some(owner) = owner {
                    insert_unique(&mut env.method_returns, (owner, fname.to_owned()), ret);
                } else if node.parent().is_some_and(|p| p.kind() == "source_file") {
                    insert_unique(&mut env.fn_returns, fname.to_owned(), ret);
                }
            }
            "variable_declaration" if node.parent().is_some_and(|p| p.kind() == "source_file") => {
                if zig_is_import_decl(node, source) {
                    return;
                }
                if let Some((vname, ty_node, init, _)) = zig_var_decl_parts(node, source) {
                    let ty = ty_node
                        .and_then(|t| {
                            zig_type_from_node(t, source, None, &env, MAX_TYPE_UNWRAP_DEPTH)
                        })
                        .or_else(|| {
                            init.and_then(|v| zig_simple_value_type(v, source, None, &env))
                        });
                    if let Some(ty) = ty {
                        insert_unique(&mut env.top_level_vars, vname.to_owned(), ty);
                    }
                }
            }
            _ => {}
        });

        env
    }

    fn is_this_alias(&self, owner: Option<&str>, name: &str) -> bool {
        owner.is_some_and(|o| {
            self.this_aliases
                .get(o)
                .is_some_and(|aliases| aliases.contains(name))
        })
    }
}

fn zig_type_from_node(
    node: Node<'_>,
    source: &str,
    self_owner: Option<&str>,
    env: &ZigFileEnv,
    depth: u8,
) -> Option<ZigType> {
    if depth == 0 {
        return None;
    }
    match node.kind() {
        "pointer_type"
        | "nullable_type"
        | "comptime_type_expression"
        | "parenthesized_expression" => {
            let mut cur = node.walk();
            let inner = node
                .named_children(&mut cur)
                .filter(|c| !matches!(c.kind(), "byte_alignment" | "address_space" | "comment"))
                .last()?;
            zig_type_from_node(inner, source, self_owner, env, depth - 1)
        }
        "error_union_type" => {
            let ok = node.child_by_field_name("ok")?;
            zig_type_from_node(ok, source, self_owner, env, depth - 1)
        }
        "slice_type" | "array_type" => {
            let mut cur = node.walk();
            let elem = node
                .named_children(&mut cur)
                .filter(|c| !matches!(c.kind(), "byte_alignment" | "address_space" | "comment"))
                .last()?;
            let inner = zig_type_from_node(elem, source, self_owner, env, depth - 1)?;
            Some(ZigType::Slice(Box::new(inner)))
        }
        "builtin_function" if zig_is_this_call(node, source) => {
            self_owner.map(|o| ZigType::Named(o.to_owned()))
        }
        "identifier" => {
            let name = text(node, source);
            if zig_is_builtin_type_name(name) {
                return None;
            }
            if env.is_this_alias(self_owner, name) {
                return self_owner.map(|o| ZigType::Named(o.to_owned()));
            }
            if self_owner.is_none() && env.file_this_aliases.contains(name) {
                return None;
            }
            (!name.is_empty()).then(|| ZigType::Named(name.to_owned()))
        }
        "field_expression" => {
            let member = text(node.child_by_field_name("member")?, source);
            if zig_is_builtin_type_name(member) {
                return None;
            }
            if let Some(obj) = node.child_by_field_name("object")
                && obj.kind() == "identifier"
            {
                let obj_name = text(obj, source);
                return Some(ZigType::Named(format!("{obj_name}.{member}")));
            }
            Some(ZigType::Named(member.to_owned()))
        }
        _ => None,
    }
}

fn zig_unwrap_transparent(mut node: Node<'_>) -> Node<'_> {
    for _ in 0..16 {
        match node.kind() {
            "parenthesized_expression"
            | "try_expression"
            | "comptime_expression"
            | "nosuspend_expression"
            | "dereference_expression"
            | "null_coercion_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "catch_expression" => {
                let Some(inner) = node.named_child(0) else {
                    break;
                };
                node = inner;
            }
            "unary_expression"
                if node
                    .child_by_field_name("operator")
                    .is_some_and(|op| op.kind() == "&") =>
            {
                let Some(inner) = node.child_by_field_name("argument") else {
                    break;
                };
                node = inner;
            }
            _ => break,
        }
    }
    node
}

fn zig_simple_value_type(
    value: Node<'_>,
    source: &str,
    self_owner: Option<&str>,
    env: &ZigFileEnv,
) -> Option<ZigType> {
    let value = zig_unwrap_transparent(value);
    if value.kind() == "struct_initializer" {
        let ty_expr = value.named_child(0)?;
        return zig_type_from_node(ty_expr, source, self_owner, env, MAX_TYPE_UNWRAP_DEPTH);
    }
    None
}

fn zig_payload_has_name(payload: Node<'_>, name: &str, source: &str) -> bool {
    let mut cur = payload.walk();
    payload
        .named_children(&mut cur)
        .any(|c| c.kind() == "identifier" && text(c, source) == name)
}

fn zig_binding_type(
    from: Node<'_>,
    name: &str,
    ctx: ZigCtx<'_>,
    depth: u8,
) -> BindingLookup<ZigType> {
    let source = ctx.source;
    let self_owner = enclosing_zig_container(from, source);
    let mut child = from;
    while let Some(scope) = child.parent() {
        match scope.kind() {
            "block" => {
                let mut cur = scope.walk();
                let mut matched = None;
                for stmt in scope.named_children(&mut cur) {
                    if stmt.start_byte() >= child.start_byte() {
                        break;
                    }
                    if stmt.kind() == "variable_declaration"
                        && let Some((vname, ty_node, init, _)) = zig_var_decl_parts(stmt, source)
                        && vname == name
                    {
                        let ty = ty_node
                            .and_then(|t| {
                                zig_type_from_node(
                                    t,
                                    source,
                                    self_owner.as_deref(),
                                    ctx.env,
                                    MAX_TYPE_UNWRAP_DEPTH,
                                )
                            })
                            .or_else(|| {
                                let val = init?;
                                if depth > 0 {
                                    zig_expr_type(val, stmt, ctx, depth - 1)
                                } else {
                                    zig_simple_value_type(
                                        val,
                                        source,
                                        self_owner.as_deref(),
                                        ctx.env,
                                    )
                                }
                            });
                        matched = Some(match ty {
                            Some(t) => BindingLookup::Typed(t),
                            None => BindingLookup::UntypedLocal,
                        });
                    }
                }
                if let Some(found) = matched {
                    return found;
                }
            }
            "if_statement" | "if_expression" | "while_statement" | "while_expression" => {
                if scope.child_by_field_name("condition") != Some(child) {
                    let mut cur = scope.walk();
                    if let Some(payload) = scope
                        .named_children(&mut cur)
                        .find(|c| c.kind() == "payload")
                        && zig_payload_has_name(payload, name, source)
                    {
                        let ty = (depth > 0)
                            .then(|| {
                                let cond = scope.child_by_field_name("condition")?;
                                zig_expr_type(cond, scope, ctx, depth - 1)
                            })
                            .flatten();
                        return match ty {
                            Some(t) => BindingLookup::Typed(t),
                            None => BindingLookup::UntypedLocal,
                        };
                    }
                }
            }
            "for_statement" | "for_expression" => {
                let mut cur = scope.walk();
                let mut payload = None;
                let mut iterable = None;
                for ch in scope.named_children(&mut cur) {
                    if ch.kind() == "payload" {
                        payload = Some(ch);
                        break;
                    }
                    if iterable.is_none() && ch != child {
                        iterable = Some(ch);
                    }
                }
                if let Some(pl) = payload
                    && pl.end_byte() <= child.start_byte()
                    && zig_payload_has_name(pl, name, source)
                {
                    let ty = (depth > 0)
                        .then(|| match zig_expr_type(iterable?, scope, ctx, depth - 1)? {
                            ZigType::Slice(inner) => Some(*inner),
                            _ => None,
                        })
                        .flatten();
                    return match ty {
                        Some(t) => BindingLookup::Typed(t),
                        None => BindingLookup::UntypedLocal,
                    };
                }
            }
            "function_declaration" => {
                let mut cur = scope.walk();
                if let Some(params) = scope
                    .named_children(&mut cur)
                    .find(|c| c.kind() == "parameters")
                    && params != child
                {
                    let mut pcur = params.walk();
                    for param in params.named_children(&mut pcur) {
                        if param.kind() == "parameter"
                            && param
                                .child_by_field_name("name")
                                .is_some_and(|n| text(n, source) == name)
                        {
                            let ty = param.child_by_field_name("type").and_then(|t| {
                                zig_type_from_node(
                                    t,
                                    source,
                                    self_owner.as_deref(),
                                    ctx.env,
                                    MAX_TYPE_UNWRAP_DEPTH,
                                )
                            });
                            return match ty {
                                Some(t) => BindingLookup::Typed(t),
                                None => BindingLookup::UntypedLocal,
                            };
                        }
                    }
                }
            }
            _ => {}
        }
        child = scope;
    }
    BindingLookup::NotBound
}

fn zig_expr_type(expr: Node<'_>, context: Node<'_>, ctx: ZigCtx<'_>, depth: u8) -> Option<ZigType> {
    let expr = zig_unwrap_transparent(expr);
    let source = ctx.source;
    let self_owner = enclosing_zig_container(context, source);
    match expr.kind() {
        "struct_initializer" => zig_simple_value_type(expr, source, self_owner.as_deref(), ctx.env),
        "binary_expression"
            if expr
                .child_by_field_name("operator")
                .is_some_and(|op| text(op, source) == "orelse") =>
        {
            if depth == 0 {
                return None;
            }
            zig_expr_type(expr.child_by_field_name("left")?, context, ctx, depth - 1)
        }
        "identifier" => {
            let name = text(expr, source);
            match zig_binding_type(context, name, ctx, depth) {
                BindingLookup::Typed(ty) => Some(ty),
                BindingLookup::UntypedLocal => None,
                BindingLookup::NotBound => {
                    if ctx.imported_qualifiers.contains(name) {
                        return Some(ZigType::Named(name.to_owned()));
                    }
                    if ctx.env.is_this_alias(self_owner.as_deref(), name) {
                        return self_owner.map(ZigType::Named);
                    }
                    if self_owner.is_none() && ctx.env.file_this_aliases.contains(name) {
                        return None;
                    }
                    if let Some(Some(ty)) = ctx.env.top_level_vars.get(name) {
                        return Some(ty.clone());
                    }
                    (is_upper_ident(name) && !zig_is_builtin_type_name(name))
                        .then(|| ZigType::Named(name.to_owned()))
                }
            }
        }
        "index_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            match zig_expr_type(obj, context, ctx, depth - 1)? {
                ZigType::Slice(inner) => Some(*inner),
                ZigType::Named(_) => None,
            }
        }
        "field_expression" => {
            if depth == 0 {
                return None;
            }
            let obj = expr.child_by_field_name("object")?;
            let member = text(expr.child_by_field_name("member")?, source);
            let obj_unwrapped = zig_unwrap_transparent(obj);
            if obj_unwrapped.kind() == "identifier" {
                let ns = text(obj_unwrapped, source);
                if ctx.imported_qualifiers.contains(ns)
                    && is_upper_ident(member)
                    && matches!(
                        zig_binding_type(context, ns, ctx, 0),
                        BindingLookup::NotBound
                    )
                {
                    return Some(ZigType::Named(format!("{ns}.{member}")));
                }
            }
            let owner_ty = zig_expr_type(obj, context, ctx, depth - 1)?;
            let owner = owner_ty.as_named()?;
            let short_owner = owner.rsplit('.').next().unwrap_or(owner);
            ctx.env
                .struct_fields
                .get(&(short_owner.to_owned(), member.to_owned()))
                .and_then(|o| o.clone())
        }
        "call_expression" => {
            if depth == 0 {
                return None;
            }
            let func = zig_unwrap_transparent(expr.child_by_field_name("function")?);
            match func.kind() {
                "identifier" => {
                    let fname = text(func, source);
                    if let Some(ref owner) = self_owner
                        && let Some(Some(ret)) = ctx
                            .env
                            .method_returns
                            .get(&(owner.clone(), fname.to_owned()))
                    {
                        return Some(ret.clone());
                    }
                    ctx.env.fn_returns.get(fname).and_then(|o| o.clone())
                }
                "field_expression" => {
                    let obj = func.child_by_field_name("object")?;
                    let method = text(func.child_by_field_name("member")?, source);
                    let recv_ty = zig_expr_type(obj, context, ctx, depth - 1)?;
                    let owner = recv_ty.as_named()?;
                    let short_owner = owner.rsplit('.').next().unwrap_or(owner);
                    ctx.env
                        .method_returns
                        .get(&(short_owner.to_owned(), method.to_owned()))
                        .and_then(|o| o.clone())
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn zig_receiver_type(name_node: Node<'_>, ctx: ZigCtx<'_>) -> Option<String> {
    let field_expr = name_node
        .parent()
        .filter(|p| p.kind() == "field_expression")?;
    if field_expr.child_by_field_name("member") != Some(name_node) {
        return None;
    }
    let call = field_expr.parent().filter(|c| {
        c.kind() == "call_expression" && c.child_by_field_name("function") == Some(field_expr)
    })?;
    let obj = field_expr.child_by_field_name("object")?;
    zig_expr_type(obj, call, ctx, MAX_RECEIVER_DEPTH)?
        .as_named()
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Elixir module, alias, import & receiver resolution
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ElixirFileEnv {
    /// Local `def`/`defp`/`defdelegate`/`defmacro`/`defmacrop` names per `defmodule` node id.
    local_defs: HashMap<usize, HashSet<String>>,
}

#[derive(Clone, Copy)]
struct ElixirCtx<'a> {
    source: &'a str,
    env: &'a ElixirFileEnv,
}

fn elixir_clean_alias(raw: &str) -> String {
    if raw.bytes().any(|b| b.is_ascii_whitespace()) {
        raw.chars().filter(|c| !c.is_whitespace()).collect()
    } else {
        raw.to_owned()
    }
}

fn elixir_defmodule_name(node: Node<'_>, source: &str) -> Option<String> {
    if node.kind() != "call" {
        return None;
    }
    let target = node.child_by_field_name("target")?;
    if target.kind() != "identifier" || text(target, source) != "defmodule" {
        return None;
    }
    let mut cur = node.walk();
    let args = node
        .named_children(&mut cur)
        .find(|c| c.kind() == "arguments")?;
    let first = args.named_child(0)?;
    (first.kind() == "alias").then(|| elixir_clean_alias(text(first, source)))
}

/// Returns `(innermost_defmodule_id, innermost_declared_name, full_dotted_module_name)`.
fn enclosing_elixir_module(from: Node<'_>, source: &str) -> Option<(usize, String, String)> {
    let mut parts = Vec::new();
    let mut inner: Option<(usize, String)> = None;
    let mut cur = from;
    while let Some(parent) = cur.parent() {
        if let Some(name) = elixir_defmodule_name(parent, source) {
            if inner.is_none() {
                inner = Some((parent.id(), name.clone()));
            }
            parts.push(name);
        }
        cur = parent;
    }
    let (id, short) = inner?;
    parts.reverse();
    Some((id, short, parts.join(".")))
}

enum ElixirDirective {
    /// `alias MyApp.Orders` / `alias MyApp.Orders, as: Ord` / `alias MyApp.{Orders, Billing}`
    Aliases(Vec<(String, String)>),
    /// `import MyApp.Helpers` (optional `only:` function names)
    Import {
        module: String,
        only: Vec<String>,
        has_only: bool,
    },
    /// `use ExUnit.Case` / `require Logger`
    ModuleRef(String),
}

fn elixir_resolve_module_prefix(node: Node<'_>, from: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "alias" => Some(elixir_clean_alias(text(node, source))),
        "identifier" if text(node, source) == "__MODULE__" => {
            enclosing_elixir_module(from, source).map(|(_, _, full)| full)
        }
        "dot" => {
            let left =
                elixir_resolve_module_prefix(node.child_by_field_name("left")?, from, source)?;
            let right = node.child_by_field_name("right")?;
            if right.kind() == "alias" {
                Some(format!(
                    "{left}.{}",
                    elixir_clean_alias(text(right, source))
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn elixir_parse_directive(call: Node<'_>, source: &str) -> Option<ElixirDirective> {
    if call.kind() != "call" {
        return None;
    }
    let target = call.child_by_field_name("target")?;
    if target.kind() != "identifier" {
        return None;
    }
    let directive = text(target, source);
    if !matches!(directive, "alias" | "import" | "require" | "use") {
        return None;
    }
    let mut cur = call.walk();
    let args = call
        .named_children(&mut cur)
        .find(|c| c.kind() == "arguments")?;
    let arg0 = args.named_child(0)?;

    // Check keyword options (`as: Ord`, `only: [foo: 1, bar: 2]`).
    let mut as_alias: Option<String> = None;
    let mut only_fns: Vec<String> = Vec::new();
    let mut has_only = false;
    let mut acur = args.walk();
    for arg in args.named_children(&mut acur).skip(1) {
        if arg.kind() == "keywords" {
            let mut kcur = arg.walk();
            for pair in arg.named_children(&mut kcur) {
                if pair.kind() != "pair" {
                    continue;
                }
                let Some(key) = pair.child_by_field_name("key") else {
                    continue;
                };
                let key_name = text(key, source).trim().trim_end_matches(':');
                let Some(val) = pair.child_by_field_name("value") else {
                    continue;
                };
                if key_name == "as" && val.kind() == "alias" {
                    as_alias = Some(elixir_clean_alias(text(val, source)));
                } else if key_name == "only" && val.kind() == "list" {
                    has_only = true;
                    let mut lcur = val.walk();
                    for item in val.named_children(&mut lcur) {
                        if item.kind() == "keywords" {
                            let mut ikcur = item.walk();
                            for kw_pair in item.named_children(&mut ikcur) {
                                if kw_pair.kind() == "pair"
                                    && let Some(k) = kw_pair.child_by_field_name("key")
                                {
                                    let fn_name = text(k, source).trim().trim_end_matches(':');
                                    if !fn_name.is_empty() {
                                        only_fns.push(fn_name.to_owned());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    match directive {
        "alias" => {
            // Multi-alias: `alias MyApp.{Orders, Billing, Sub.Item}` or `alias __MODULE__.{A, B}`.
            if arg0.kind() == "dot"
                && let Some(right) = arg0.child_by_field_name("right")
                && right.kind() == "tuple"
            {
                let prefix =
                    elixir_resolve_module_prefix(arg0.child_by_field_name("left")?, call, source)?;
                let mut entries = Vec::new();
                let mut tcur = right.walk();
                for item in right.named_children(&mut tcur) {
                    if item.kind() == "alias" {
                        let sub = elixir_clean_alias(text(item, source));
                        let full = format!("{prefix}.{sub}");
                        let short = sub.rsplit('.').next().unwrap_or(&sub).to_owned();
                        entries.push((short, full));
                    }
                }
                return (!entries.is_empty()).then_some(ElixirDirective::Aliases(entries));
            }
            let full = elixir_resolve_module_prefix(arg0, call, source)?;
            let short =
                as_alias.unwrap_or_else(|| full.rsplit('.').next().unwrap_or(&full).to_owned());
            Some(ElixirDirective::Aliases(vec![(short, full)]))
        }
        "import" => {
            let module = elixir_resolve_module_prefix(arg0, call, source)?;
            Some(ElixirDirective::Import {
                module,
                only: only_fns,
                has_only,
            })
        }
        "require" => {
            let module = elixir_resolve_module_prefix(arg0, call, source)?;
            if let Some(short) = as_alias {
                return Some(ElixirDirective::Aliases(vec![(short, module)]));
            }
            Some(ElixirDirective::ModuleRef(module))
        }
        "use" => {
            let module = elixir_resolve_module_prefix(arg0, call, source)?;
            Some(ElixirDirective::ModuleRef(module))
        }
        _ => None,
    }
}

/// Emits `Kind::Reference` targets for Elixir multi-alias directives
/// (`alias MyApp.{Orders, Billing}`) and `__MODULE__` aliases, which `ELIXIR_TAGS`
/// does not capture with a simple `(alias)` pattern.
fn elixir_collect_multi_alias_refs(
    call: Node<'_>,
    source: &str,
    out: &mut Vec<(String, usize, std::ops::Range<usize>)>,
) {
    let Some(target) = call.child_by_field_name("target") else {
        return;
    };
    if target.kind() != "identifier" || text(target, source) != "alias" {
        return;
    }
    let mut cur = call.walk();
    let Some(args) = call
        .named_children(&mut cur)
        .find(|c| c.kind() == "arguments")
    else {
        return;
    };
    let Some(arg0) = args.named_child(0) else {
        return;
    };
    // Plain `alias MyApp.Orders` is already captured by ELIXIR_TAGS; emit for `dot` forms.
    if arg0.kind() != "dot" {
        return;
    }
    if let Some(ElixirDirective::Aliases(entries)) = elixir_parse_directive(call, source) {
        let line = call.start_position().row + 1;
        let range = call.byte_range();
        for (_, full) in entries {
            out.push((full, line, range.clone()));
        }
    }
}

impl ElixirFileEnv {
    fn build(root: Node<'_>, source: &str) -> Self {
        let mut env = Self::default();
        walk(root, |node| {
            if node.kind() != "call" {
                return;
            }
            let Some(target) = node.child_by_field_name("target") else {
                return;
            };
            if target.kind() != "identifier" {
                return;
            }
            let def_kw = text(target, source);
            if !matches!(
                def_kw,
                "def"
                    | "defp"
                    | "defdelegate"
                    | "defguard"
                    | "defguardp"
                    | "defn"
                    | "defnp"
                    | "defmacro"
                    | "defmacrop"
            ) {
                return;
            }
            let Some((mod_id, _, _)) = enclosing_elixir_module(node, source) else {
                return;
            };
            let mut cur = node.walk();
            let Some(args) = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "arguments")
            else {
                return;
            };
            let Some(head) = args.named_child(0) else {
                return;
            };
            let head = if head.kind() == "binary_operator"
                && head
                    .child_by_field_name("operator")
                    .is_some_and(|op| text(op, source) == "when")
            {
                let Some(left) = head.child_by_field_name("left") else {
                    return;
                };
                left
            } else {
                head
            };
            let fn_name = match head.kind() {
                "identifier" => Some(text(head, source)),
                "call" => head
                    .child_by_field_name("target")
                    .filter(|t| t.kind() == "identifier")
                    .map(|t| text(t, source)),
                _ => None,
            };
            if let Some(name) = fn_name
                && !name.is_empty()
            {
                env.local_defs
                    .entry(mod_id)
                    .or_default()
                    .insert(name.to_owned());
            }
        });
        env
    }
}

fn elixir_lookup_alias(from: Node<'_>, alias_first: &str, source: &str) -> Option<String> {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if matches!(scope.kind(), "do_block" | "body" | "source") {
            let mut cur = scope.walk();
            let mut matched = None;
            for stmt in scope.named_children(&mut cur) {
                if stmt.start_byte() >= child.start_byte() {
                    break;
                }
                if stmt.kind() == "call"
                    && let Some(ElixirDirective::Aliases(entries)) =
                        elixir_parse_directive(stmt, source)
                {
                    for (short, full) in entries {
                        if short == alias_first {
                            matched = Some(full);
                        }
                    }
                }
            }
            if matched.is_some() {
                return matched;
            }
        }
        child = scope;
    }
    None
}

fn elixir_lookup_import_only(from: Node<'_>, fn_name: &str, source: &str) -> Option<String> {
    let mut child = from;
    while let Some(scope) = child.parent() {
        if matches!(scope.kind(), "do_block" | "body" | "source") {
            let mut cur = scope.walk();
            let mut matched = None;
            for stmt in scope.named_children(&mut cur) {
                if stmt.start_byte() >= child.start_byte() {
                    break;
                }
                if stmt.kind() == "call"
                    && let Some(ElixirDirective::Import {
                        module,
                        only,
                        has_only: true,
                    }) = elixir_parse_directive(stmt, source)
                    && only.iter().any(|f| f == fn_name)
                {
                    matched = Some(module);
                }
            }
            if matched.is_some() {
                return matched;
            }
        }
        child = scope;
    }
    None
}

fn elixir_receiver_type(name_node: Node<'_>, ctx: ElixirCtx<'_>) -> Option<String> {
    let source = ctx.source;
    let parent = name_node.parent()?;
    // Remote call: `Orders.create(...)`, `MyApp.Orders.create(...)`, `__MODULE__.run(...)`, `x |> Orders.create()`.
    if parent.kind() == "dot" && parent.child_by_field_name("right") == Some(name_node) {
        let left = parent.child_by_field_name("left")?;
        if left.kind() == "alias" {
            let raw = elixir_clean_alias(text(left, source));
            let (first, rest) = raw
                .split_once('.')
                .map_or((raw.as_str(), None), |(f, r)| (f, Some(r)));
            if let Some(resolved) = elixir_lookup_alias(parent, first, source) {
                return Some(match rest {
                    Some(sub) => format!("{resolved}.{sub}"),
                    None => resolved,
                });
            }
            return Some(raw);
        }
        if left.kind() == "identifier" && text(left, source) == "__MODULE__" {
            return enclosing_elixir_module(parent, source).map(|(_, short, _)| short);
        }
        return None;
    }
    // Bare local or `import ..., only: [...]` call inside a module.
    let fn_name = text(name_node, source);
    if let Some((mod_id, mod_name, _)) = enclosing_elixir_module(name_node, source)
        && ctx
            .env
            .local_defs
            .get(&mod_id)
            .is_some_and(|defs| defs.contains(fn_name))
    {
        return Some(mod_name);
    }
    elixir_lookup_import_only(name_node, fn_name, source)
}

/// The kinds of C# type that can be nested, and that can hold one.
pub const CSHARP_NESTED_TYPES: &[&str] = &["class", "struct", "interface", "record", "enum"];
const CSHARP_TYPE_OWNERS: &[&str] = &["class", "struct", "interface", "record"];

/// What qualifies a C# type name, as `Outer` in `Outer.Inner` and `A.B` in
/// `A.B.C`: the identifiers before it, generic arguments left out.
fn csharp_qualifier(name_node: Node<'_>, source: &str) -> Option<String> {
    let mut node = name_node;
    if node.parent()?.kind() == "generic_name" {
        node = node.parent()?;
    }
    let parent = node.parent()?;
    if parent.child_by_field_name("name") != Some(node) {
        return None;
    }
    let left = match parent.kind() {
        "qualified_name" => parent.child_by_field_name("qualifier")?,
        "member_access_expression" => parent.child_by_field_name("expression")?,
        _ => return None,
    };
    let mut parts = Vec::new();
    csharp_name_parts(left, source, &mut parts)?;
    Some(parts.join("."))
}

fn csharp_name_parts<'s>(node: Node<'_>, source: &'s str, parts: &mut Vec<&'s str>) -> Option<()> {
    match node.kind() {
        "identifier" => parts.push(text(node, source)),
        "generic_name" => parts.push(text(node.named_child(0)?, source)),
        "qualified_name" => {
            csharp_name_parts(node.child_by_field_name("qualifier")?, source, parts)?;
            csharp_name_parts(node.child_by_field_name("name")?, source, parts)?;
        }
        "member_access_expression" => {
            csharp_name_parts(node.child_by_field_name("expression")?, source, parts)?;
            csharp_name_parts(node.child_by_field_name("name")?, source, parts)?;
        }
        // `global::App` names a namespace, which a type path leaves out.
        "alias_qualified_name" => {
            csharp_name_parts(node.child_by_field_name("name")?, source, parts)?;
        }
        _ => return None,
    }
    Some(())
}

/// The type nested in an enclosing type that a bare C# type name inside it
/// means, as `Outer.Inner` for `new Inner()` in a method of `Outer`: C#
/// looks in the enclosing types, innermost first, before the namespace.
fn csharp_nested_target(
    definitions: &[Definition],
    spans: &[(usize, usize)],
    range: std::ops::Range<usize>,
    name: &str,
) -> Option<usize> {
    let mut owners: Vec<usize> = (0..definitions.len())
        .filter(|&id| {
            spans[id].0 <= range.start
                && range.end <= spans[id].1
                && CSHARP_TYPE_OWNERS.contains(&definitions[id].kind.as_str())
        })
        .collect();
    owners.sort_by_key(|&id| std::cmp::Reverse(spans[id].0));
    owners.into_iter().find_map(|owner| {
        let nested = format!("{}.{name}", definitions[owner].name);
        let mut found = (0..definitions.len()).filter(|&id| {
            definitions[id].name == nested
                && CSHARP_NESTED_TYPES.contains(&definitions[id].kind.as_str())
        });
        let first = found.next()?;
        found.next().is_none().then_some(first)
    })
}

fn walk<'tree>(root: Node<'tree>, mut visit: impl FnMut(Node<'tree>)) {
    let mut cursor = root.walk();
    loop {
        visit(cursor.node());
        if cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

fn literal(value: &str) -> Option<&str> {
    let value = value.trim_start_matches(['r', 'R', 'u', 'U', 'b', 'B']);
    for quote in ["\"\"\"", "'''", "\"", "'", "\u{60}"] {
        if let Some(body) = value
            .strip_prefix(quote)
            .and_then(|body| body.strip_suffix(quote))
        {
            return Some(body);
        }
    }
    None
}

fn sql_name_cow(value: &str) -> Cow<'_, str> {
    if value
        .bytes()
        .all(|b| !b.is_ascii_uppercase() && !b.is_ascii_whitespace() && b != b'"' && b != b'`')
    {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    for (idx, part) in value.split('.').enumerate() {
        if idx > 0 {
            out.push('.');
        }
        let cleaned = part.trim().trim_matches(['"', '\u{60}']);
        for ch in cleaned.chars() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    Cow::Owned(out)
}

fn sql_name(value: &str) -> String {
    sql_name_cow(value).into_owned()
}

fn embedded_sql<'a>(kind: &str, node: Node<'_>, source: &'a str) -> Option<&'a str> {
    if !matches!(
        kind,
        "string"
            | "template_string"
            | "string_literal"
            | "interpreted_string_literal"
            | "raw_string_literal"
    ) || node.has_error()
    {
        return None;
    }
    let body = literal(text(node, source))?;
    let first = body.split_whitespace().next()?;
    (first.eq_ignore_ascii_case("SELECT")
        || first.eq_ignore_ascii_case("WITH")
        || first.eq_ignore_ascii_case("INSERT")
        || first.eq_ignore_ascii_case("UPDATE")
        || first.eq_ignore_ascii_case("DELETE"))
    .then_some(body)
}

// ---------------------------------------------------------------------------
// Multi-framework HTTP route extraction & in-file router prefixes
// ---------------------------------------------------------------------------

#[derive(Default)]
struct RoutePrefixes {
    /// Server router/group/controller variable prefixes (`router` -> `"/api/v1"`).
    server: HashMap<String, String>,
    /// Named route-registration function prefixes (`orderRoutes` -> `"/api/v1"` for Fastify `register`).
    fn_server: HashMap<String, String>,
    /// HTTP client instance base URLs (`api` -> `"/api/v1"` for `axios.create` / `ky.create` / `$fetch.create` / `httpx.Client`).
    client: HashMap<String, String>,
}

fn route_literal<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    let raw = text(node, source);
    let stripped = raw.trim_start_matches(['r', 'R', 'u', 'U', 'b', 'B', 'f', 'F', '@']);
    for quote in ["\"\"\"", "'''", "\"", "'", "\u{60}"] {
        if let Some(body) = stripped
            .strip_prefix(quote)
            .and_then(|body| body.strip_suffix(quote))
        {
            return Some(body);
        }
    }
    None
}

fn js_route_url_template(node: Node<'_>, source: &str) -> Option<String> {
    js_route_url_with_base("", node, source)
}

fn js_route_url_with_base(base: &str, node: Node<'_>, source: &str) -> Option<String> {
    let raw = match node.kind() {
        "string" | "template_string" => route_literal(node, source)?.to_owned(),
        "binary_expression" => {
            let mut parts = String::new();
            collect_js_concat_url(node, source, &mut parts)?;
            parts
        }
        _ => return None,
    };
    if base.is_empty() {
        normalize_route_template(&raw)
    } else {
        join_route_paths(base, &raw)
    }
}

fn collect_js_concat_url(node: Node<'_>, source: &str, out: &mut String) -> Option<()> {
    match node.kind() {
        "string" | "template_string" => {
            out.push_str(route_literal(node, source)?);
            Some(())
        }
        "binary_expression" => {
            let op = node.child_by_field_name("operator")?;
            if text(op, source) != "+" {
                return None;
            }
            collect_js_concat_url(node.child_by_field_name("left")?, source, out)?;
            collect_js_concat_url(node.child_by_field_name("right")?, source, out)
        }
        _ => {
            if out.ends_with('/') {
                out.push_str(":param");
                Some(())
            } else {
                None
            }
        }
    }
}

fn py_route_url_with_base(base: &str, node: Node<'_>, source: &str) -> Option<String> {
    let raw = match node.kind() {
        "string" => route_literal(node, source)?.to_owned(),
        "binary_operator" => {
            let mut parts = String::new();
            collect_py_concat_url(node, source, &mut parts)?;
            parts
        }
        _ => return None,
    };
    if base.is_empty() {
        normalize_route_template(&raw)
    } else {
        join_route_paths(base, &raw)
    }
}

fn collect_py_concat_url(node: Node<'_>, source: &str, out: &mut String) -> Option<()> {
    match node.kind() {
        "string" => {
            out.push_str(route_literal(node, source)?);
            Some(())
        }
        "binary_operator" => {
            let op = node.child_by_field_name("operator")?;
            if text(op, source) != "+" {
                return None;
            }
            collect_py_concat_url(node.child_by_field_name("left")?, source, out)?;
            collect_py_concat_url(node.child_by_field_name("right")?, source, out)
        }
        _ => {
            if out.ends_with('/') {
                out.push_str(":param");
                Some(())
            } else {
                None
            }
        }
    }
}

/// Converts a Django `re_path(r"^api/orders/(?P<id>[0-9]+)/$", ...)` regex
/// pattern into a route template string suitable for `join_route_paths`.
fn normalize_django_re_path(raw: &str) -> String {
    let s = raw.trim().trim_start_matches('^').trim_end_matches('$');
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let mut depth = 1usize;
            i += 1;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            out.push_str(":param");
        } else if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push(bytes[i + 1] as char);
            i += 2;
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn js_object_string_prop<'a>(obj: Node<'_>, keys: &[&str], source: &'a str) -> Option<&'a str> {
    if obj.kind() != "object" {
        return None;
    }
    let mut cur = obj.walk();
    for entry in obj.named_children(&mut cur) {
        if entry.kind() == "pair"
            && let Some(k) = entry.child_by_field_name("key")
            && let kstr = text(k, source)
            && keys.contains(&literal(kstr).unwrap_or(kstr))
            && let Some(v) = entry.child_by_field_name("value")
            && let Some(lit) = route_literal(v, source)
        {
            return Some(lit);
        }
    }
    None
}

fn py_kwarg_value<'a>(args: Node<'a>, names: &[&str], source: &str) -> Option<Node<'a>> {
    let mut cur = args.walk();
    for arg in args.named_children(&mut cur) {
        if arg.kind() == "keyword_argument"
            && let Some(k) = arg.child_by_field_name("name")
            && names.contains(&text(k, source))
        {
            return arg.child_by_field_name("value");
        }
    }
    None
}

fn py_positional_args<'a>(args: Node<'a>) -> Vec<Node<'a>> {
    let mut cur = args.walk();
    args.named_children(&mut cur)
        .filter(|a| a.kind() != "keyword_argument")
        .collect()
}

fn is_route_candidate(grammar: Grammar, kind: &str) -> bool {
    match grammar.family() {
        Grammar::Python => matches!(kind, "decorator" | "call"),
        Grammar::JavaScript => matches!(kind, "call_expression" | "method_definition"),
        Grammar::Go => kind == "call_expression",
        Grammar::Java if grammar == Grammar::Java => kind == "method_declaration",
        Grammar::CSharp => matches!(kind, "method_declaration" | "invocation_expression"),
        Grammar::Php => matches!(
            kind,
            "method_declaration" | "scoped_call_expression" | "member_call_expression"
        ),
        Grammar::Ruby => kind == "call",
        _ => false,
    }
}

fn js_chain_prefix(mut expr: Node<'_>, prefixes: &RoutePrefixes, source: &str) -> String {
    let mut segments: Vec<String> = Vec::new();
    for _ in 0..16 {
        expr = js_unwrap_transparent(expr);
        match expr.kind() {
            "identifier" => {
                if let Some(pfx) = prefixes.server.get(text(expr, source)) {
                    segments.push(pfx.clone());
                }
                break;
            }
            "new_expression" => {
                if let Some(ctor) = expr.child_by_field_name("constructor")
                    && text(ctor, source) == "Elysia"
                    && let Some(arg0) = expr
                        .child_by_field_name("arguments")
                        .and_then(|a| a.named_child(0))
                    && let Some(lit) = js_object_string_prop(arg0, &["prefix"], source)
                    && let Some(norm) = join_route_paths("", lit)
                {
                    segments.push(norm);
                }
                break;
            }
            "call_expression" => {
                let Some(func) = expr
                    .child_by_field_name("function")
                    .filter(|f| f.kind() == "member_expression")
                else {
                    break;
                };
                if let Some(prop) = func.child_by_field_name("property")
                    && matches!(text(prop, source), "basePath" | "prefix")
                    && let Some(arg0) = expr
                        .child_by_field_name("arguments")
                        .and_then(|a| a.named_child(0))
                    && let Some(lit) = route_literal(arg0, source)
                    && let Some(norm) = join_route_paths("", lit)
                {
                    segments.push(norm);
                }
                let Some(obj) = func.child_by_field_name("object") else {
                    break;
                };
                expr = obj;
            }
            _ => break,
        }
    }
    segments.reverse();
    let mut out = String::new();
    for seg in segments {
        if let Some(joined) = join_route_paths(&out, &seg) {
            out = joined;
        }
    }
    out
}

fn js_enclosing_route_prefix(node: Node<'_>, prefixes: &RoutePrefixes, source: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "call_expression" => {
                if let Some(func) = parent
                    .child_by_field_name("function")
                    .filter(|f| f.kind() == "member_expression")
                    && let Some(prop) = func.child_by_field_name("property")
                    && let Some(args) = parent.child_by_field_name("arguments")
                {
                    let prop_name = text(prop, source);
                    let mut acur = args.walk();
                    let arg_nodes: Vec<Node<'_>> = args.named_children(&mut acur).collect();
                    // Elysia `app.group('/api/v1', app => ...)`
                    if prop_name == "group"
                        && arg_nodes.len() >= 2
                        && let Some(lit) = route_literal(arg_nodes[0], source)
                    {
                        parts.push(lit.to_owned());
                        if let Some(obj) = func.child_by_field_name("object") {
                            let outer = js_chain_prefix(obj, prefixes, source);
                            if !outer.is_empty() {
                                parts.push(outer);
                            }
                        }
                    } else if prop_name == "register"
                        // Fastify `fastify.register(async (f) => { ... }, { prefix: '/api/v1' })`
                        && arg_nodes.len() >= 2
                        && let Some(lit) = js_object_string_prop(arg_nodes[1], &["prefix"], source)
                    {
                        parts.push(lit.to_owned());
                    }
                }
            }
            "function_declaration" => {
                if let Some(name) = parent.child_by_field_name("name").map(|n| text(n, source))
                    && let Some(pfx) = prefixes.fn_server.get(name)
                {
                    parts.push(pfx.clone());
                }
            }
            "variable_declarator" => {
                if let Some(name) = parent
                    .child_by_field_name("name")
                    .filter(|n| n.kind() == "identifier")
                    .map(|n| text(n, source))
                    && let Some(pfx) = prefixes.fn_server.get(name)
                {
                    parts.push(pfx.clone());
                }
            }
            _ => {}
        }
        cur = parent;
    }
    parts.reverse();
    let mut out = String::new();
    for part in parts {
        if let Some(joined) = join_route_paths(&out, &part) {
            out = joined;
        }
    }
    out
}

fn go_chain_prefix(mut expr: Node<'_>, prefixes: &RoutePrefixes, source: &str) -> String {
    let mut segments: Vec<String> = Vec::new();
    for _ in 0..16 {
        match expr.kind() {
            "identifier" => {
                if let Some(pfx) = prefixes.server.get(text(expr, source)) {
                    segments.push(pfx.clone());
                }
                break;
            }
            "call_expression" => {
                let Some(sel) = expr
                    .child_by_field_name("function")
                    .filter(|f| f.kind() == "selector_expression")
                else {
                    break;
                };
                if sel
                    .child_by_field_name("field")
                    .is_some_and(|f| text(f, source) == "Group")
                    && let Some(arg0) = expr
                        .child_by_field_name("arguments")
                        .and_then(|a| a.named_child(0))
                    && let Some(lit) = route_literal(arg0, source)
                    && let Some(norm) = join_route_paths("", lit)
                {
                    segments.push(norm);
                }
                let Some(op) = sel.child_by_field_name("operand") else {
                    break;
                };
                expr = op;
            }
            _ => break,
        }
    }
    segments.reverse();
    let mut out = String::new();
    for seg in segments {
        if let Some(joined) = join_route_paths(&out, &seg) {
            out = joined;
        }
    }
    out
}

fn go_record_group_prefix(
    lhs: Node<'_>,
    rhs: Node<'_>,
    source: &str,
    prefixes: &mut RoutePrefixes,
) {
    if lhs.kind() != "identifier" || rhs.kind() != "call_expression" {
        return;
    }
    let full = go_chain_prefix(rhs, prefixes, source);
    if !full.is_empty() {
        prefixes.server.insert(text(lhs, source).to_owned(), full);
    }
}

fn collect_route_prefix(
    grammar: Grammar,
    kind: &str,
    node: Node<'_>,
    source: &str,
    prefixes: &mut RoutePrefixes,
) {
    match grammar.family() {
        Grammar::Python if kind == "assignment" => {
            let Some(left) = node.child_by_field_name("left") else {
                return;
            };
            if left.kind() != "identifier" {
                return;
            }
            let Some(right) = node.child_by_field_name("right") else {
                return;
            };
            if right.kind() != "call" {
                return;
            }
            let Some(func) = right.child_by_field_name("function") else {
                return;
            };
            let callee = text(func, source);
            let short = callee.rsplit('.').next().unwrap_or(callee);
            let Some(args) = right.child_by_field_name("arguments") else {
                return;
            };
            if matches!(short, "APIRouter" | "Blueprint") {
                if let Some(val) = py_kwarg_value(args, &["prefix", "url_prefix"], source)
                    && let Some(lit) = route_literal(val, source)
                    && let Some(norm) = join_route_paths("", lit)
                {
                    prefixes.server.insert(text(left, source).to_owned(), norm);
                }
            } else if matches!(short, "Client" | "AsyncClient" | "Session")
                && matches!(
                    callee,
                    "httpx.Client"
                        | "httpx.AsyncClient"
                        | "Client"
                        | "AsyncClient"
                        | "requests.Session"
                        | "Session"
                )
            {
                let base = py_kwarg_value(args, &["base_url"], source)
                    .and_then(|v| route_literal(v, source))
                    .and_then(|lit| join_route_paths("", lit))
                    .unwrap_or_default();
                prefixes.client.insert(text(left, source).to_owned(), base);
            }
        }
        Grammar::Python if kind == "with_item" => {
            let Some(val) = node.child_by_field_name("value") else {
                return;
            };
            if val.kind() != "as_pattern" {
                return;
            }
            let Some(call) = val.named_child(0).filter(|c| c.kind() == "call") else {
                return;
            };
            let Some(alias) = val.child_by_field_name("alias") else {
                return;
            };
            let alias_name = text(alias, source).trim();
            if alias_name.is_empty()
                || alias_name.contains(|c: char| !c.is_alphanumeric() && c != '_')
            {
                return;
            }
            let Some(func) = call.child_by_field_name("function") else {
                return;
            };
            let callee = text(func, source);
            if matches!(
                callee,
                "httpx.Client"
                    | "httpx.AsyncClient"
                    | "Client"
                    | "AsyncClient"
                    | "requests.Session"
                    | "Session"
            ) {
                let base = call
                    .child_by_field_name("arguments")
                    .and_then(|args| py_kwarg_value(args, &["base_url"], source))
                    .and_then(|v| route_literal(v, source))
                    .and_then(|lit| join_route_paths("", lit))
                    .unwrap_or_default();
                prefixes.client.insert(alias_name.to_owned(), base);
            }
        }
        Grammar::Python if kind == "call" => {
            let Some(func) = node.child_by_field_name("function") else {
                return;
            };
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let callee = text(func, source);
            // FastAPI `app.include_router(router, prefix="/api/v1")` &
            // Flask `app.register_blueprint(bp, url_prefix="/api/v1")`.
            if let Some((obj, method_name)) = callee.rsplit_once('.')
                && matches!(method_name, "include_router" | "register_blueprint")
            {
                let pos = py_positional_args(args);
                let router_arg = pos
                    .first()
                    .copied()
                    .or_else(|| py_kwarg_value(args, &["router", "blueprint"], source));
                let Some(router_id) = router_arg.filter(|r| r.kind() == "identifier") else {
                    return;
                };
                let kw_pfx = py_kwarg_value(args, &["prefix", "url_prefix"], source)
                    .and_then(|v| route_literal(v, source))
                    .unwrap_or("");
                let parent_pfx = prefixes.server.get(obj).map(String::as_str).unwrap_or("");
                let rname = text(router_id, source);
                let child_pfx = prefixes.server.get(rname).map(String::as_str).unwrap_or("");
                let outer = if parent_pfx.is_empty() {
                    kw_pfx.to_owned()
                } else if kw_pfx.is_empty() {
                    parent_pfx.to_owned()
                } else {
                    join_route_paths(parent_pfx, kw_pfx).unwrap_or_else(|| kw_pfx.to_owned())
                };
                let combined = if outer.is_empty() {
                    child_pfx.to_owned()
                } else if child_pfx.is_empty() {
                    join_route_paths("", &outer).unwrap_or(outer)
                } else {
                    join_route_paths(&outer, child_pfx).unwrap_or(outer)
                };
                if !combined.is_empty() {
                    prefixes.server.insert(rname.to_owned(), combined);
                }
                return;
            }
            // Django `path("api/v1/", include(order_patterns))` same-file prefix.
            if matches!(callee, "path" | "re_path")
                || callee.ends_with(".path")
                || callee.ends_with(".re_path")
            {
                let pos = py_positional_args(args);
                if pos.len() >= 2
                    && let Some(raw_lit) = route_literal(pos[0], source)
                    && pos[1].kind() == "call"
                    && let Some(inc_fn) = pos[1].child_by_field_name("function")
                    && matches!(text(inc_fn, source).rsplit('.').next(), Some("include"))
                    && let Some(inc_arg0) = pos[1]
                        .child_by_field_name("arguments")
                        .and_then(|a| a.named_child(0))
                    && inc_arg0.kind() == "identifier"
                    && let Some(norm) = join_route_paths("", raw_lit)
                {
                    prefixes
                        .server
                        .insert(text(inc_arg0, source).to_owned(), norm);
                }
            }
        }
        Grammar::JavaScript if kind == "variable_declarator" => {
            let Some(lhs) = node
                .child_by_field_name("name")
                .filter(|n| n.kind() == "identifier")
            else {
                return;
            };
            let Some(val) = node.child_by_field_name("value") else {
                return;
            };
            let val = js_unwrap_transparent(val);
            let var_name = text(lhs, source);
            // `const api = axios.create({ baseURL: '/api/v1' })` / `ky.create({ prefixUrl })` / `$fetch.create({ baseURL })`
            if val.kind() == "call_expression"
                && let Some(func) = val.child_by_field_name("function")
                && let callee = text(func, source)
                && matches!(
                    callee,
                    "axios.create" | "ky.create" | "ky.extend" | "$fetch.create" | "ofetch.create"
                )
            {
                let base = val
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
                    .and_then(|obj| {
                        js_object_string_prop(obj, &["baseURL", "prefixUrl", "baseUrl"], source)
                    })
                    .and_then(|lit| join_route_paths("", lit))
                    .unwrap_or_default();
                prefixes.client.insert(var_name.to_owned(), base);
                return;
            }
            // `const app = new Elysia({ prefix: '/api/v1' })` / `const api = new Hono().basePath('/api')` / `const v1 = api.basePath('/v1')`
            let pfx = js_chain_prefix(val, prefixes, source);
            if !pfx.is_empty() {
                prefixes.server.insert(var_name.to_owned(), pfx);
            }
        }
        Grammar::JavaScript if kind == "call_expression" => {
            let Some(func) = node.child_by_field_name("function") else {
                return;
            };
            if func.kind() != "member_expression" {
                return;
            }
            let Some(prop) = func.child_by_field_name("property") else {
                return;
            };
            let prop_name = text(prop, source);
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let mut cur = args.walk();
            let arg_nodes: Vec<Node<'_>> = args.named_children(&mut cur).collect();
            if matches!(prop_name, "use" | "route") {
                if arg_nodes.len() >= 2
                    && let Some(lit) = route_literal(arg_nodes[0], source)
                    && let Some(norm) = join_route_paths("", lit)
                {
                    let last = *arg_nodes.last().unwrap();
                    if last.kind() == "identifier" {
                        let parent_pfx = func
                            .child_by_field_name("object")
                            .map(|o| js_chain_prefix(o, prefixes, source))
                            .unwrap_or_default();
                        if let Some(full) = join_route_paths(&parent_pfx, &norm) {
                            prefixes.server.insert(text(last, source).to_owned(), full);
                        }
                    }
                }
            } else if prop_name == "register"
                && arg_nodes.len() >= 2
                && arg_nodes[0].kind() == "identifier"
                && let Some(lit) = js_object_string_prop(arg_nodes[1], &["prefix"], source)
                && let Some(norm) = join_route_paths("", lit)
            {
                let parent_pfx = func
                    .child_by_field_name("object")
                    .map(|o| js_chain_prefix(o, prefixes, source))
                    .unwrap_or_default();
                if let Some(full) = join_route_paths(&parent_pfx, &norm) {
                    prefixes
                        .fn_server
                        .insert(text(arg_nodes[0], source).to_owned(), full);
                }
            }
        }
        Grammar::Go if matches!(kind, "short_var_declaration" | "assignment_statement") => {
            let (Some(left), Some(right)) = (
                node.child_by_field_name("left"),
                node.child_by_field_name("right"),
            ) else {
                return;
            };
            let (Some(lhs), Some(rhs)) = (left.named_child(0), right.named_child(0)) else {
                return;
            };
            go_record_group_prefix(lhs, rhs, source, prefixes);
        }
        Grammar::Go if kind == "var_spec" => {
            let (Some(lhs), Some(rhs)) = (
                node.child_by_field_name("name"),
                node.child_by_field_name("value")
                    .and_then(|v| v.named_child(0).or(Some(v))),
            ) else {
                return;
            };
            go_record_group_prefix(lhs, rhs, source, prefixes);
        }
        Grammar::Go if kind == "call_expression" => {
            // Chi `r.Mount("/api", subRouter)`
            let Some(sel) = node
                .child_by_field_name("function")
                .filter(|f| f.kind() == "selector_expression")
            else {
                return;
            };
            if sel
                .child_by_field_name("field")
                .is_some_and(|f| text(f, source) == "Mount")
                && let Some(args) = node.child_by_field_name("arguments")
            {
                let mut cur = args.walk();
                let arg_nodes: Vec<Node<'_>> = args.named_children(&mut cur).collect();
                if arg_nodes.len() >= 2
                    && let Some(lit) = route_literal(arg_nodes[0], source)
                    && arg_nodes[1].kind() == "identifier"
                {
                    let parent_pfx = sel
                        .child_by_field_name("operand")
                        .map(|o| go_chain_prefix(o, prefixes, source))
                        .unwrap_or_default();
                    if let Some(full) = join_route_paths(&parent_pfx, lit) {
                        prefixes
                            .server
                            .insert(text(arg_nodes[1], source).to_owned(), full);
                    }
                }
            }
        }
        Grammar::CSharp if kind == "variable_declarator" => {
            // ASP.NET Minimal API `var api = app.MapGroup("/api/v1");`
            let Some(lhs) = node
                .child_by_field_name("name")
                .filter(|n| n.kind() == "identifier")
            else {
                return;
            };
            let mut cur = node.walk();
            let Some(inv) = node
                .named_children(&mut cur)
                .find(|c| c.kind() == "invocation_expression")
            else {
                return;
            };
            let Some(ma) = inv
                .child_by_field_name("function")
                .filter(|f| f.kind() == "member_access_expression")
            else {
                return;
            };
            if ma
                .child_by_field_name("name")
                .is_some_and(|n| text(n, source) == "MapGroup")
                && let Some(arg0) = inv
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
                && let Some(lit) = csharp_arg_literal(arg0, source)
            {
                let parent_pfx = ma
                    .child_by_field_name("expression")
                    .filter(|e| e.kind() == "identifier")
                    .and_then(|e| prefixes.server.get(text(e, source)))
                    .map(String::as_str)
                    .unwrap_or("");
                if let Some(full) = join_route_paths(parent_pfx, lit) {
                    prefixes.server.insert(text(lhs, source).to_owned(), full);
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn push_server_route(
    method: Option<HttpMethod>,
    path: String,
    handler: usize,
    routes: &mut Vec<Route>,
    seen_routes: &mut HashSet<(Option<HttpMethod>, String, usize)>,
) {
    if seen_routes.insert((method, path.clone(), handler)) {
        routes.push(Route {
            method,
            path,
            handler,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn push_client_route<'a>(
    method: Option<HttpMethod>,
    path: String,
    from: Option<usize>,
    line: usize,
    references: &mut Vec<Reference>,
    seen: &mut HashSet<ReferenceKey<'a>>,
) {
    let qualifier = method.map(|m| m.as_str().to_owned());
    let key = (
        Kind::Route as u8,
        line,
        from,
        Cow::Owned(path.clone()),
        qualifier.clone(),
        None,
    );
    if !seen.contains(&key) {
        seen.insert(key);
        references.push(Reference {
            qualifier,
            target: None,
            name: path,
            from,
            line,
            kind: Kind::Route,
        });
    }
}

fn js_fetch_method(call: Node<'_>, source: &str) -> Option<HttpMethod> {
    let args = call.child_by_field_name("arguments")?;
    let mut cur = args.walk();
    let arg_nodes: Vec<Node<'_>> = args.named_children(&mut cur).collect();
    let Some(opts) = arg_nodes.get(1) else {
        // `fetch(url)` without options defaults to HTTP GET.
        return Some(HttpMethod::Get);
    };
    if opts.kind() != "object" {
        // Dynamic options variable: method is unknown at call site.
        return None;
    }
    let mut ocur = opts.walk();
    for entry in opts.named_children(&mut ocur) {
        if entry.kind() == "pair"
            && let Some(key) = entry.child_by_field_name("key")
            && let key_raw = text(key, source)
            && literal(key_raw).unwrap_or(key_raw) == "method"
        {
            let val = entry.child_by_field_name("value")?;
            return route_literal(val, source).and_then(HttpMethod::parse);
        }
    }
    // Options object literal without a `method` field still defaults to GET.
    Some(HttpMethod::Get)
}

fn find_local_handler_def(definitions: &[Definition], name: &str) -> Option<usize> {
    let mut matches = definitions
        .iter()
        .enumerate()
        .filter(|(_, d)| d.name == name && d.path == name);
    let (first, _) = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn find_member_handler_def(definitions: &[Definition], owner: &str, name: &str) -> Option<usize> {
    let expected = format!("{owner}::{name}");
    let mut matches = definitions
        .iter()
        .enumerate()
        .filter(|(_, d)| d.path == expected);
    let (first, _) = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn js_handler_id(
    handler_node: Node<'_>,
    call_node: Node<'_>,
    ctx: JsCtx<'_>,
    definitions: &[Definition],
    def_spans: &[(usize, usize)],
    strict_ident: bool,
) -> Option<usize> {
    let source = ctx.source;
    match handler_node.kind() {
        "arrow_function" | "function_expression" => {
            parent_symbol(def_spans, handler_node.byte_range())
                .or_else(|| parent_symbol(def_spans, call_node.byte_range()))
        }
        "identifier" => {
            find_local_handler_def(definitions, text(handler_node, source)).or_else(|| {
                (!strict_ident)
                    .then(|| parent_symbol(def_spans, call_node.byte_range()))
                    .flatten()
            })
        }
        "member_expression" => {
            let prop = text(handler_node.child_by_field_name("property")?, source);
            let obj = handler_node.child_by_field_name("object")?;
            if let Some(owner) = js_expr_type(obj, call_node, ctx, MAX_RECEIVER_DEPTH)
                .and_then(|ty| ty.as_named().map(str::to_owned))
                && let Some(id) = find_member_handler_def(definitions, &owner, prop)
            {
                return Some(id);
            }
            (!strict_ident)
                .then(|| parent_symbol(def_spans, call_node.byte_range()))
                .flatten()
        }
        // Reject object literals / arrays / strings / numbers (client payloads, not handlers).
        _ => None,
    }
}

fn go_enclosing_route_prefix(node: Node<'_>, prefixes: &RoutePrefixes, source: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut outermost_operand: Option<Node<'_>> = None;
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "call_expression"
            && let Some(sel) = parent
                .child_by_field_name("function")
                .filter(|f| f.kind() == "selector_expression")
            && sel
                .child_by_field_name("field")
                .is_some_and(|f| text(f, source) == "Route")
            && let Some(arg0) = parent
                .child_by_field_name("arguments")
                .and_then(|a| a.named_child(0))
            && let Some(lit) = route_literal(arg0, source)
        {
            parts.push(lit.to_owned());
            outermost_operand = sel.child_by_field_name("operand");
        }
        cur = parent;
    }
    if let Some(op) = outermost_operand {
        let outer = go_chain_prefix(op, prefixes, source);
        if !outer.is_empty() {
            parts.push(outer);
        }
    }
    parts.reverse();
    let mut out = String::new();
    for part in parts {
        if let Some(joined) = join_route_paths(&out, &part) {
            out = joined;
        }
    }
    out
}

fn go_handler_id(
    handler_node: Node<'_>,
    call_node: Node<'_>,
    ctx: GoCtx<'_>,
    definitions: &[Definition],
    def_spans: &[(usize, usize)],
) -> Option<usize> {
    let source = ctx.source;
    match handler_node.kind() {
        "identifier" => find_local_handler_def(definitions, text(handler_node, source))
            .or_else(|| parent_symbol(def_spans, call_node.byte_range())),
        "selector_expression" => {
            let field = text(handler_node.child_by_field_name("field")?, source);
            let op = handler_node.child_by_field_name("operand")?;
            if let Some(GoType::Named(owner)) = go_expr_type(op, call_node, ctx, MAX_RECEIVER_DEPTH)
            {
                let resolved = go_resolve_method_owner(ctx.env, &owner, field);
                if let Some(id) = find_member_handler_def(definitions, resolved, field) {
                    return Some(id);
                }
            }
            parent_symbol(def_spans, call_node.byte_range())
        }
        "func_literal" => parent_symbol(def_spans, call_node.byte_range()),
        // Unwrap single-arg handler adapters like `http.HandlerFunc(getOrder)`.
        "call_expression" => {
            let inner = handler_node
                .child_by_field_name("arguments")
                .and_then(|a| {
                    let first = a.named_child(0)?;
                    (a.named_child_count() == 1).then_some(first)
                })?;
            match inner.kind() {
                "identifier" | "selector_expression" | "func_literal" => {
                    go_handler_id(inner, call_node, ctx, definitions, def_spans)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn nestjs_decorator_call<'a>(dec: Node<'_>, source: &'a str) -> Option<(&'a str, Option<&'a str>)> {
    let expr = dec.named_child(0)?;
    if expr.kind() != "call_expression" {
        return None;
    }
    let func = expr.child_by_field_name("function")?;
    let name = text(func, source);
    let short = name.rsplit('.').next().unwrap_or(name);
    let arg = expr
        .child_by_field_name("arguments")
        .and_then(|a| a.named_child(0))
        .and_then(|a| route_literal(a, source));
    Some((short, arg))
}

fn nestjs_class_prefix(method_node: Node<'_>, source: &str) -> Option<String> {
    let mut cur = method_node;
    let class_node = loop {
        cur = cur.parent()?;
        if matches!(
            cur.kind(),
            "class_declaration" | "abstract_class_declaration"
        ) {
            break cur;
        }
    };
    let check_decorators = |container: Node<'_>| {
        let mut cursor = container.walk();
        for child in container.named_children(&mut cursor) {
            if child.kind() == "decorator"
                && let Some(("Controller", arg)) = nestjs_decorator_call(child, source)
            {
                return Some(arg.unwrap_or("").to_owned());
            }
        }
        None
    };
    check_decorators(class_node).or_else(|| {
        class_node
            .parent()
            .filter(|p| p.kind() == "export_statement")
            .and_then(check_decorators)
    })
}

fn java_annotation_route_args<'a>(
    ann: Node<'_>,
    source: &'a str,
) -> (Option<&'a str>, Vec<HttpMethod>) {
    let mut path = None;
    let mut methods = Vec::new();
    let Some(args) = ann.child_by_field_name("arguments") else {
        return (path, methods);
    };
    let mut cur = args.walk();
    for child in args.named_children(&mut cur) {
        match child.kind() {
            "string_literal" => {
                if path.is_none() {
                    path = route_literal(child, source);
                }
            }
            "element_value_pair" => {
                let Some(key) = child.child_by_field_name("key").map(|k| text(k, source)) else {
                    continue;
                };
                let Some(val) = child.child_by_field_name("value") else {
                    continue;
                };
                if matches!(key, "value" | "path") {
                    if let Some(lit) = route_literal(val, source) {
                        path = Some(lit);
                    }
                } else if key == "method" {
                    let raw = text(val, source);
                    for part in raw.split(|c: char| !c.is_ascii_alphanumeric()) {
                        if let Some(m) = HttpMethod::parse(part) {
                            methods.push(m);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    (path, methods)
}

fn java_spring_class_prefix(method_node: Node<'_>, source: &str) -> String {
    let mut cur = method_node;
    let class_node = loop {
        let Some(p) = cur.parent() else {
            return String::new();
        };
        if matches!(p.kind(), "class_declaration" | "interface_declaration") {
            break p;
        }
        cur = p;
    };
    let mut ccur = class_node.walk();
    let Some(mods) = class_node
        .named_children(&mut ccur)
        .find(|c| c.kind() == "modifiers")
    else {
        return String::new();
    };
    let mut mcur = mods.walk();
    for ann in mods.named_children(&mut mcur) {
        if ann.kind() == "annotation"
            && let Some(name) = ann.child_by_field_name("name")
            && text(name, source)
                .rsplit('.')
                .next()
                .is_some_and(|n| matches!(n, "RequestMapping" | "Path"))
            && let (Some(p), _) = java_annotation_route_args(ann, source)
        {
            return p.to_owned();
        }
    }
    String::new()
}

fn csharp_arg_literal<'a>(arg: Node<'_>, source: &'a str) -> Option<&'a str> {
    if arg.kind() == "argument" {
        let mut cur = arg.walk();
        for ch in arg.named_children(&mut cur) {
            if let Some(lit) = route_literal(ch, source) {
                return Some(lit);
            }
        }
        None
    } else {
        route_literal(arg, source)
    }
}

fn csharp_attr_first_string<'a>(attr: Node<'_>, source: &'a str) -> Option<&'a str> {
    let mut cur = attr.walk();
    let args = attr
        .named_children(&mut cur)
        .find(|c| c.kind() == "attribute_argument_list")?;
    let mut acur = args.walk();
    for arg in args.named_children(&mut acur) {
        if arg.kind() == "attribute_argument" {
            let mut inner = arg.walk();
            for ch in arg.named_children(&mut inner) {
                if let Some(lit) = route_literal(ch, source) {
                    return Some(lit);
                }
            }
        } else if let Some(lit) = route_literal(arg, source) {
            return Some(lit);
        }
    }
    None
}

fn csharp_aspnet_class_prefix(method_node: Node<'_>, source: &str) -> String {
    let mut cur = method_node;
    let class_node = loop {
        let Some(p) = cur.parent() else {
            return String::new();
        };
        if p.kind() == "class_declaration" {
            break p;
        }
        cur = p;
    };
    let controller_name = class_node
        .child_by_field_name("name")
        .map(|n| text(n, source))
        .unwrap_or("");
    let short_ctrl = controller_name
        .strip_suffix("Controller")
        .unwrap_or(controller_name)
        .to_ascii_lowercase();
    let mut ccur = class_node.walk();
    for list in class_node.named_children(&mut ccur) {
        if list.kind() != "attribute_list" {
            continue;
        }
        let mut lcur = list.walk();
        for attr in list.named_children(&mut lcur) {
            if attr.kind() != "attribute" {
                continue;
            }
            let Some(name_node) = attr.child_by_field_name("name") else {
                continue;
            };
            let raw = text(name_node, source);
            let short = raw.rsplit(['.', ':']).next().unwrap_or(raw);
            let short = short.strip_suffix("Attribute").unwrap_or(short);
            if short == "Route"
                && let Some(tmpl) = csharp_attr_first_string(attr, source)
            {
                return tmpl.replace("[controller]", &short_ctrl);
            }
        }
    }
    String::new()
}

fn php_route_attr_info<'a>(
    attr: Node<'_>,
    source: &'a str,
) -> Option<(Option<&'a str>, Vec<HttpMethod>)> {
    let mut cur = attr.walk();
    let mut name_str = None;
    let mut params = None;
    for ch in attr.named_children(&mut cur) {
        match ch.kind() {
            "name" | "qualified_name" => name_str = Some(text(ch, source)),
            "arguments" => params = Some(ch),
            _ => {}
        }
    }
    let short = name_str?.rsplit('\\').next().unwrap_or(name_str?);
    if short != "Route" {
        return None;
    }
    let mut path = None;
    let mut methods = Vec::new();
    if let Some(args) = params {
        let mut acur = args.walk();
        for arg in args.named_children(&mut acur) {
            if arg.kind() != "argument" {
                continue;
            }
            let key = arg.child_by_field_name("name").map(|n| text(n, source));
            let mut icur = arg.walk();
            let val = arg
                .named_children(&mut icur)
                .find(|c| Some(*c) != arg.child_by_field_name("name"));
            let Some(val) = val else { continue };
            match key {
                None | Some("path") => {
                    if path.is_none()
                        && let Some(lit) = route_literal(val, source)
                    {
                        path = Some(lit);
                    }
                }
                Some("methods") => {
                    if let Some(lit) = route_literal(val, source)
                        && let Some(m) = HttpMethod::parse(lit)
                    {
                        methods.push(m);
                    } else {
                        walk(val, |n| {
                            if let Some(lit) = route_literal(n, source)
                                && let Some(m) = HttpMethod::parse(lit)
                            {
                                methods.push(m);
                            }
                        });
                    }
                }
                _ => {}
            }
        }
    }
    Some((path, methods))
}

fn php_class_route_prefix(method_node: Node<'_>, source: &str) -> String {
    let mut cur = method_node;
    let class_node = loop {
        let Some(p) = cur.parent() else {
            return String::new();
        };
        if p.kind() == "class_declaration" {
            break p;
        }
        cur = p;
    };
    let Some(attrs) = class_node.child_by_field_name("attributes") else {
        return String::new();
    };
    let mut found = String::new();
    walk(attrs, |n| {
        if found.is_empty()
            && n.kind() == "attribute"
            && let Some((Some(p), _)) = php_route_attr_info(n, source)
        {
            found = p.to_owned();
        }
    });
    found
}

fn php_enclosing_laravel_prefix(node: Node<'_>, source: &str) -> String {
    let mut parts = Vec::new();
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "member_call_expression"
            && parent
                .child_by_field_name("name")
                .is_some_and(|n| text(n, source) == "group")
            && let Some(obj) = parent.child_by_field_name("object")
            && matches!(
                obj.kind(),
                "scoped_call_expression" | "member_call_expression"
            )
            && obj
                .child_by_field_name("name")
                .is_some_and(|n| text(n, source) == "prefix")
            && let Some(arg0) = obj
                .child_by_field_name("arguments")
                .and_then(|a| a.named_child(0))
        {
            let mut icur = arg0.walk();
            if let Some(lit) = arg0
                .named_children(&mut icur)
                .find_map(|c| route_literal(c, source))
                .or_else(|| route_literal(arg0, source))
            {
                parts.push(lit);
            }
        }
        cur = parent;
    }
    parts.reverse();
    let mut out = String::new();
    for p in parts {
        if let Some(joined) = join_route_paths(&out, p) {
            out = joined;
        }
    }
    out
}

fn py_extract_methods_kwarg(args: Node<'_>, source: &str) -> Vec<HttpMethod> {
    let mut methods = Vec::new();
    if let Some(val) = py_kwarg_value(args, &["methods"], source) {
        let mut vcur = val.walk();
        for item in val.named_children(&mut vcur) {
            if let Some(lit) = route_literal(item, source)
                && let Some(m) = HttpMethod::parse(lit)
            {
                methods.push(m);
            }
        }
    }
    methods
}

fn py_enclosing_assignment<'a>(node: Node<'a>, source: &'a str) -> Option<(Node<'a>, &'a str)> {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "assignment"
            && let Some(left) = parent.child_by_field_name("left")
            && left.kind() == "identifier"
        {
            let name = text(left, source);
            if !name.is_empty() {
                return Some((parent, name));
            }
        }
        cur = parent;
    }
    None
}

fn py_django_or_starlette_handler<'a>(
    view_node: Node<'_>,
    call_node: Node<'_>,
    source: &'a str,
    definitions: &mut Vec<Definition>,
    def_spans: &mut Vec<(usize, usize)>,
    references: &mut Vec<Reference>,
    seen_refs: &mut HashSet<ReferenceKey<'a>>,
) -> Option<usize> {
    // Reject literal data arguments or `include(...)` calls.
    if matches!(
        view_node.kind(),
        "string" | "integer" | "float" | "true" | "false" | "none" | "list" | "dictionary"
    ) {
        return None;
    }
    if view_node.kind() == "call"
        && view_node
            .child_by_field_name("function")
            .is_some_and(|f| matches!(text(f, source).rsplit('.').next(), Some("include")))
    {
        return None;
    }
    let resolved = match view_node.kind() {
        "identifier" => find_local_handler_def(definitions, text(view_node, source)),
        "attribute" => {
            let attr = text(view_node.child_by_field_name("attribute")?, source);
            let obj = view_node.child_by_field_name("object")?;
            if obj.kind() == "identifier" {
                find_member_handler_def(definitions, text(obj, source), attr)
                    .or_else(|| find_local_handler_def(definitions, attr))
            } else {
                find_local_handler_def(definitions, attr)
            }
        }
        "call" => {
            // `OrderView.as_view()` -> link to `OrderView` class in same file if present.
            let func = view_node.child_by_field_name("function")?;
            if func.kind() == "attribute"
                && func
                    .child_by_field_name("attribute")
                    .is_some_and(|a| text(a, source) == "as_view")
                && let Some(obj) = func.child_by_field_name("object")
                && obj.kind() == "identifier"
            {
                find_local_handler_def(definitions, text(obj, source))
            } else {
                None
            }
        }
        _ => None,
    };
    if let Some(id) = resolved {
        return Some(id);
    }
    let handler_id = parent_symbol(def_spans, call_node.byte_range()).or_else(|| {
        // Fallback when `urlpatterns` sits inside a non-top-level block.
        let (assign, var_name) = py_enclosing_assignment(call_node, source)?;
        let span = (assign.start_byte(), assign.end_byte());
        Some(
            def_spans
                .iter()
                .position(|&s| s == span)
                .unwrap_or_else(|| {
                    let id = definitions.len();
                    let left = assign.child_by_field_name("left").unwrap_or(assign);
                    definitions.push(Definition {
                        bytes: assign.byte_range(),
                        signature_start: assign.start_byte(),
                        header_end: left.end_byte(),
                        name: var_name.to_owned(),
                        path: var_name.to_owned(),
                        kind: "variable".to_owned(),
                        start: assign.start_position().row + 1,
                        end: last_line(assign),
                        declaration: left.start_position().row + 1,
                        test: false,
                    });
                    def_spans.push(span);
                    id
                }),
        )
    })?;
    // Link the enclosing URL table/function -> external view handler (e.g. `views.order_detail`).
    let (ref_name, ref_qual) = match view_node.kind() {
        "attribute" => {
            let attr = view_node
                .child_by_field_name("attribute")
                .map(|a| text(a, source));
            let obj = view_node
                .child_by_field_name("object")
                .and_then(|o| py_dotted_ident_chain(o, source));
            (attr, obj)
        }
        "identifier" => (Some(text(view_node, source)), None),
        _ => (None, None),
    };
    if let Some(rname) = ref_name {
        let line = view_node.start_position().row + 1;
        let key = (
            Kind::Reference as u8,
            line,
            Some(handler_id),
            Cow::Borrowed(rname),
            ref_qual.clone(),
            None,
        );
        if !seen_refs.contains(&key) {
            seen_refs.insert(key);
            references.push(Reference {
                qualifier: ref_qual,
                target: None,
                name: rname.to_owned(),
                from: Some(handler_id),
                line,
                kind: Kind::Reference,
            });
        }
    }
    Some(handler_id)
}

#[allow(clippy::too_many_arguments)]
fn extract_routes<'a>(
    grammar: Grammar,
    node: Node<'_>,
    source: &'a str,
    imported_qualifiers: &HashSet<String>,
    type_env: &FileTypeEnv,
    prefixes: &RoutePrefixes,
    definitions: &mut Vec<Definition>,
    def_spans: &mut Vec<(usize, usize)>,
    routes: &mut Vec<Route>,
    seen_routes: &mut HashSet<(Option<HttpMethod>, String, usize)>,
    references: &mut Vec<Reference>,
    seen_refs: &mut HashSet<ReferenceKey<'a>>,
) {
    match grammar.family() {
        Grammar::Python if node.kind() == "decorator" => {
            let Some(call) = node.named_child(0).filter(|n| n.kind() == "call") else {
                return;
            };
            let Some(func) = call.child_by_field_name("function") else {
                return;
            };
            let callee = text(func, source);
            let Some((obj, method_name)) = callee.rsplit_once('.') else {
                return;
            };
            let direct_method = HttpMethod::parse(method_name);
            let is_route_fn = matches!(method_name, "route" | "api_route");
            if direct_method.is_none() && !is_route_fn {
                return;
            }
            let Some(args) = call.child_by_field_name("arguments") else {
                return;
            };
            let pos = py_positional_args(args);
            let route_arg = pos
                .first()
                .copied()
                .or_else(|| py_kwarg_value(args, &["path", "rule"], source));
            let Some(raw_route) = route_arg.and_then(|a| route_literal(a, source)) else {
                return;
            };
            let prefix = prefixes.server.get(obj).map(String::as_str).unwrap_or("");
            let Some(normalized) = join_route_paths(prefix, raw_route) else {
                return;
            };
            let Some(handler_node) = node
                .parent()
                .and_then(|p| p.child_by_field_name("definition"))
            else {
                return;
            };
            let Some(handler_id) = parent_symbol(def_spans, handler_node.byte_range()) else {
                return;
            };
            if let Some(m) = direct_method {
                push_server_route(Some(m), normalized, handler_id, routes, seen_routes);
            } else {
                let methods = py_extract_methods_kwarg(args, source);
                if methods.is_empty() {
                    push_server_route(None, normalized, handler_id, routes, seen_routes);
                } else {
                    for m in methods {
                        push_server_route(
                            Some(m),
                            normalized.clone(),
                            handler_id,
                            routes,
                            seen_routes,
                        );
                    }
                }
            }
        }
        Grammar::Python if node.kind() == "call" => {
            // Skip calls that are the direct child of a decorator (already handled above).
            if node.parent().is_some_and(|p| p.kind() == "decorator") {
                return;
            }
            let Some(func) = node.child_by_field_name("function") else {
                return;
            };
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let callee = text(func, source);
            let pos = py_positional_args(args);

            // 1. Python HTTP clients: `httpx.get/post/request`, `requests.get/post/request`,
            //    and same-file `httpx.Client` / `httpx.AsyncClient` / `requests.Session` instances.
            if let Some((obj, method_name)) = callee.rsplit_once('.') {
                let is_stdlib_client = matches!(obj, "httpx" | "requests");
                let client_base = prefixes.client.get(obj).map(String::as_str);
                let typed_client = (!is_stdlib_client && client_base.is_none())
                    .then(|| {
                        let FileTypeEnv::Python(py_env) = type_env else {
                            return None;
                        };
                        let obj_node = func.child_by_field_name("object")?;
                        let py_ctx = PyCtx {
                            source,
                            imported_qualifiers,
                            env: py_env,
                        };
                        let ty = py_expr_type(obj_node, node, py_ctx, MAX_RECEIVER_DEPTH)?;
                        let named = ty.as_named()?;
                        let short = named.rsplit('.').next().unwrap_or(named);
                        matches!(short, "Client" | "AsyncClient" | "Session").then_some("")
                    })
                    .flatten();
                if is_stdlib_client || client_base.is_some() || typed_client.is_some() {
                    let base = client_base.unwrap_or("");
                    if method_name == "request" {
                        let method_node = pos
                            .first()
                            .copied()
                            .or_else(|| py_kwarg_value(args, &["method"], source));
                        let url_node = pos
                            .get(1)
                            .copied()
                            .or_else(|| py_kwarg_value(args, &["url"], source));
                        if let Some(un) = url_node
                            && let Some(path) = py_route_url_with_base(base, un, source)
                        {
                            let method = method_node
                                .and_then(|m| route_literal(m, source))
                                .and_then(HttpMethod::parse);
                            push_client_route(
                                method,
                                path,
                                parent_symbol(def_spans, node.byte_range()),
                                un.start_position().row + 1,
                                references,
                                seen_refs,
                            );
                        }
                        return;
                    }
                    if let Some(m) = HttpMethod::parse(method_name) {
                        let url_node = pos
                            .first()
                            .copied()
                            .or_else(|| py_kwarg_value(args, &["url"], source));
                        if let Some(un) = url_node
                            && let Some(path) = py_route_url_with_base(base, un, source)
                        {
                            push_client_route(
                                Some(m),
                                path,
                                parent_symbol(def_spans, node.byte_range()),
                                un.start_position().row + 1,
                                references,
                                seen_refs,
                            );
                        }
                        return;
                    }
                }
                // FastAPI `app.add_api_route("/path", handler, methods=[...])` &
                // Flask `app.add_url_rule("/path", view_func=handler, methods=[...])`.
                if matches!(method_name, "add_api_route" | "add_url_rule")
                    && let Some(raw_route) = pos
                        .first()
                        .copied()
                        .or_else(|| py_kwarg_value(args, &["path", "rule"], source))
                        .and_then(|a| route_literal(a, source))
                {
                    let view_node = py_kwarg_value(args, &["endpoint", "view_func"], source)
                        .or_else(|| pos.get(1).copied());
                    let prefix = prefixes.server.get(obj).map(String::as_str).unwrap_or("");
                    if let (Some(vn), Some(normalized)) =
                        (view_node, join_route_paths(prefix, raw_route))
                        && let Some(handler_id) = py_django_or_starlette_handler(
                            vn,
                            node,
                            source,
                            definitions,
                            def_spans,
                            references,
                            seen_refs,
                        )
                    {
                        let methods = py_extract_methods_kwarg(args, source);
                        if methods.is_empty() {
                            push_server_route(None, normalized, handler_id, routes, seen_routes);
                        } else {
                            for m in methods {
                                push_server_route(
                                    Some(m),
                                    normalized.clone(),
                                    handler_id,
                                    routes,
                                    seen_routes,
                                );
                            }
                        }
                    }
                    return;
                }
            }

            // 2. Django `path("api/orders/<int:id>/", views.order_detail)` & `re_path(...)`
            let is_django_path =
                matches!(callee, "path" | "urls.path") || callee.ends_with(".urls.path");
            let is_django_re_path =
                matches!(callee, "re_path" | "urls.re_path") || callee.ends_with(".urls.re_path");
            if is_django_path || is_django_re_path {
                let route_arg = pos
                    .first()
                    .copied()
                    .or_else(|| py_kwarg_value(args, &["route"], source));
                let view_arg = pos
                    .get(1)
                    .copied()
                    .or_else(|| py_kwarg_value(args, &["view"], source));
                let (Some(rarg), Some(varg)) = (route_arg, view_arg) else {
                    return;
                };
                let Some(raw_route) = route_literal(rarg, source) else {
                    return;
                };
                let cleaned = if is_django_re_path {
                    normalize_django_re_path(raw_route)
                } else {
                    raw_route.to_owned()
                };
                let prefix = py_enclosing_assignment(node, source)
                    .and_then(|(_, var)| prefixes.server.get(var))
                    .map(String::as_str)
                    .unwrap_or("");
                let Some(normalized) = join_route_paths(prefix, &cleaned) else {
                    return;
                };
                if let Some(handler_id) = py_django_or_starlette_handler(
                    varg,
                    node,
                    source,
                    definitions,
                    def_spans,
                    references,
                    seen_refs,
                ) {
                    push_server_route(None, normalized, handler_id, routes, seen_routes);
                }
                return;
            }

            // 3. Starlette `Route("/api/orders/{id}", endpoint=get_order, methods=["GET"])`
            if callee == "Route" || callee.ends_with(".Route") {
                let route_arg = pos
                    .first()
                    .copied()
                    .or_else(|| py_kwarg_value(args, &["path"], source));
                let view_arg =
                    py_kwarg_value(args, &["endpoint"], source).or_else(|| pos.get(1).copied());
                let (Some(rarg), Some(varg)) = (route_arg, view_arg) else {
                    return;
                };
                let Some(raw_route) = route_literal(rarg, source) else {
                    return;
                };
                let Some(normalized) = join_route_paths("", raw_route) else {
                    return;
                };
                if let Some(handler_id) = py_django_or_starlette_handler(
                    varg,
                    node,
                    source,
                    definitions,
                    def_spans,
                    references,
                    seen_refs,
                ) {
                    let methods = py_extract_methods_kwarg(args, source);
                    if methods.is_empty() {
                        push_server_route(None, normalized, handler_id, routes, seen_routes);
                    } else {
                        for m in methods {
                            push_server_route(
                                Some(m),
                                normalized.clone(),
                                handler_id,
                                routes,
                                seen_routes,
                            );
                        }
                    }
                }
            }
        }
        Grammar::JavaScript if node.kind() == "call_expression" => {
            let Some(func) = node.child_by_field_name("function") else {
                return;
            };
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let mut acur = args.walk();
            let arg_nodes: Vec<Node<'_>> = args.named_children(&mut acur).collect();
            let callee = text(func, source);

            // 1. Direct fetch-like clients: `fetch`, `window.fetch`, `globalThis.fetch`,
            //    `$fetch`, `$fetch.raw`, `$fetch.native`, `ofetch`, `ky(url, opts)`.
            if matches!(
                callee,
                "fetch"
                    | "window.fetch"
                    | "globalThis.fetch"
                    | "$fetch"
                    | "$fetch.raw"
                    | "$fetch.native"
                    | "ofetch"
                    | "ky"
            ) {
                let Some(&arg0) = arg_nodes.first() else {
                    return;
                };
                let Some(path) = js_route_url_template(arg0, source) else {
                    return;
                };
                let method = js_fetch_method(node, source);
                push_client_route(
                    method,
                    path,
                    parent_symbol(def_spans, node.byte_range()),
                    arg0.start_position().row + 1,
                    references,
                    seen_refs,
                );
                return;
            }
            // Direct `axios(url, opts)` or `axios({ url, method })`
            if callee == "axios" {
                let Some(&arg0) = arg_nodes.first() else {
                    return;
                };
                if arg0.kind() == "object" {
                    let mut url_node = None;
                    let mut method = None;
                    let mut ocur = arg0.walk();
                    for entry in arg0.named_children(&mut ocur) {
                        if entry.kind() == "pair"
                            && let Some(k) = entry.child_by_field_name("key")
                            && let Some(v) = entry.child_by_field_name("value")
                        {
                            let kstr = text(k, source);
                            let kclean = literal(kstr).unwrap_or(kstr);
                            if kclean == "url" {
                                url_node = Some(v);
                            } else if kclean == "method" {
                                method = route_literal(v, source).and_then(HttpMethod::parse);
                            }
                        }
                    }
                    if let Some(un) = url_node
                        && let Some(path) = js_route_url_template(un, source)
                    {
                        push_client_route(
                            method.or(Some(HttpMethod::Get)),
                            path,
                            parent_symbol(def_spans, node.byte_range()),
                            un.start_position().row + 1,
                            references,
                            seen_refs,
                        );
                    }
                } else if let Some(path) = js_route_url_template(arg0, source) {
                    let method = js_fetch_method(node, source);
                    push_client_route(
                        method,
                        path,
                        parent_symbol(def_spans, node.byte_range()),
                        arg0.start_position().row + 1,
                        references,
                        seen_refs,
                    );
                }
                return;
            }
            // Client instance direct call: `const api = $fetch.create({ baseURL: '/api' }); api('/orders', { method: 'POST' })`
            if func.kind() == "identifier"
                && let Some(base) = prefixes.client.get(callee)
            {
                let Some(&arg0) = arg_nodes.first() else {
                    return;
                };
                if let Some(path) = js_route_url_with_base(base, arg0, source) {
                    let method = js_fetch_method(node, source);
                    push_client_route(
                        method,
                        path,
                        parent_symbol(def_spans, node.byte_range()),
                        arg0.start_position().row + 1,
                        references,
                        seen_refs,
                    );
                }
                return;
            }
            // Member client calls: `axios.*`, `ky.*`, and `axios.create` / `ky.create` / `$fetch.create` instances.
            if func.kind() == "member_expression"
                && let Some(obj) = func.child_by_field_name("object")
                && obj.kind() == "identifier"
                && let Some(prop) = func.child_by_field_name("property")
            {
                let obj_name = text(obj, source);
                let prop_name = text(prop, source);
                let client_base = if matches!(obj_name, "axios" | "ky") {
                    Some("")
                } else {
                    prefixes.client.get(obj_name).map(String::as_str)
                };
                if let Some(base) = client_base {
                    if prop_name == "request" {
                        if let Some(&arg0) = arg_nodes.first()
                            && arg0.kind() == "object"
                        {
                            let mut url_node = None;
                            let mut method = None;
                            let mut ocur = arg0.walk();
                            for entry in arg0.named_children(&mut ocur) {
                                if entry.kind() == "pair"
                                    && let Some(k) = entry.child_by_field_name("key")
                                    && let Some(v) = entry.child_by_field_name("value")
                                {
                                    let kstr = text(k, source);
                                    let kclean = literal(kstr).unwrap_or(kstr);
                                    if kclean == "url" {
                                        url_node = Some(v);
                                    } else if kclean == "method" {
                                        method =
                                            route_literal(v, source).and_then(HttpMethod::parse);
                                    }
                                }
                            }
                            if let Some(un) = url_node
                                && let Some(path) = js_route_url_with_base(base, un, source)
                            {
                                push_client_route(
                                    method,
                                    path,
                                    parent_symbol(def_spans, node.byte_range()),
                                    un.start_position().row + 1,
                                    references,
                                    seen_refs,
                                );
                            }
                        }
                        return;
                    }
                    if let Some(method) = HttpMethod::parse(prop_name)
                        && let Some(&arg0) = arg_nodes.first()
                        && let Some(path) = js_route_url_with_base(base, arg0, source)
                    {
                        push_client_route(
                            Some(method),
                            path,
                            parent_symbol(def_spans, node.byte_range()),
                            arg0.start_position().row + 1,
                            references,
                            seen_refs,
                        );
                    }
                    return;
                }
            }

            // 2. Express / Fastify / Hono / Elysia server routes:
            if func.kind() == "member_expression"
                && let Some(prop) = func.child_by_field_name("property")
            {
                let prop_name = text(prop, source);
                let FileTypeEnv::JsTs(js_env) = type_env else {
                    return;
                };
                let js_ctx = JsCtx {
                    source,
                    imported_qualifiers,
                    env: js_env,
                };
                let chain_pfx = func
                    .child_by_field_name("object")
                    .map(|o| js_chain_prefix(o, prefixes, source))
                    .unwrap_or_default();
                let block_pfx = js_enclosing_route_prefix(node, prefixes, source);
                let prefix = if block_pfx.is_empty() {
                    chain_pfx
                } else if chain_pfx.is_empty() {
                    block_pfx
                } else {
                    join_route_paths(&block_pfx, &chain_pfx).unwrap_or(chain_pfx)
                };

                // Fastify `fastify.route({ method: 'GET' | ['GET', 'POST'], url: '/api/...', handler })`
                if prop_name == "route" && arg_nodes.len() == 1 && arg_nodes[0].kind() == "object" {
                    let obj = arg_nodes[0];
                    let mut url_lit = None;
                    let mut methods = Vec::new();
                    let mut handler_node = None;
                    let mut ocur = obj.walk();
                    for entry in obj.named_children(&mut ocur) {
                        if entry.kind() == "pair"
                            && let Some(k) = entry.child_by_field_name("key")
                            && let Some(v) = entry.child_by_field_name("value")
                        {
                            let kstr = text(k, source);
                            let kclean = literal(kstr).unwrap_or(kstr);
                            match kclean {
                                "url" | "path" => url_lit = route_literal(v, source),
                                "handler" => handler_node = Some(v),
                                "method" => {
                                    if let Some(m) =
                                        route_literal(v, source).and_then(HttpMethod::parse)
                                    {
                                        methods.push(m);
                                    } else if v.kind() == "array" {
                                        let mut vcur = v.walk();
                                        for item in v.named_children(&mut vcur) {
                                            if let Some(m) = route_literal(item, source)
                                                .and_then(HttpMethod::parse)
                                            {
                                                methods.push(m);
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        } else if entry.kind() == "shorthand_property_identifier"
                            && text(entry, source) == "handler"
                        {
                            handler_node = Some(entry);
                        }
                    }
                    if let (Some(raw_route), Some(hnode)) = (url_lit, handler_node)
                        && (raw_route.starts_with('/') || !prefix.is_empty())
                        && let Some(handler_id) =
                            js_handler_id(hnode, node, js_ctx, definitions, def_spans, false)
                        && let Some(normalized) = join_route_paths(&prefix, raw_route)
                    {
                        if methods.is_empty() {
                            push_server_route(None, normalized, handler_id, routes, seen_routes);
                        } else {
                            for m in methods {
                                push_server_route(
                                    Some(m),
                                    normalized.clone(),
                                    handler_id,
                                    routes,
                                    seen_routes,
                                );
                            }
                        }
                    }
                    return;
                }

                // Hono `app.on('GET', '/api/orders/:id', handler)` or `app.on(['GET', 'POST'], '/api/orders', handler)`
                if prop_name == "on" && arg_nodes.len() >= 3 {
                    let mut methods = Vec::new();
                    if let Some(m) = route_literal(arg_nodes[0], source).and_then(HttpMethod::parse)
                    {
                        methods.push(m);
                    } else if arg_nodes[0].kind() == "array" {
                        let mut mcur = arg_nodes[0].walk();
                        for item in arg_nodes[0].named_children(&mut mcur) {
                            if let Some(m) = route_literal(item, source).and_then(HttpMethod::parse)
                            {
                                methods.push(m);
                            }
                        }
                    }
                    if !methods.is_empty()
                        && let Some(raw_route) = route_literal(arg_nodes[1], source)
                        && (raw_route.starts_with('/') || !prefix.is_empty())
                        && let Some(handler_id) = js_handler_id(
                            *arg_nodes.last().unwrap(),
                            node,
                            js_ctx,
                            definitions,
                            def_spans,
                            false,
                        )
                        && let Some(normalized) = join_route_paths(&prefix, raw_route)
                    {
                        for m in methods {
                            push_server_route(
                                Some(m),
                                normalized.clone(),
                                handler_id,
                                routes,
                                seen_routes,
                            );
                        }
                    }
                    return;
                }

                // Standard `app.get('/api/...', handler)` / Fastify `fastify.get('/api/...', opts, handler)`
                // / Elysia `app.post('/api/...', handler, { body: ... })`.
                if arg_nodes.len() < 2 {
                    return;
                }
                let method_opt = if prop_name == "all" {
                    Some(None)
                } else {
                    HttpMethod::parse(prop_name).map(Some)
                };
                let Some(method) = method_opt else {
                    return;
                };
                let Some(raw_route) = route_literal(arg_nodes[0], source) else {
                    return;
                };
                if !raw_route.starts_with('/') && prefix.is_empty() {
                    return;
                }
                let last_arg = *arg_nodes.last().unwrap();
                let handler_id = js_handler_id(
                    last_arg,
                    node,
                    js_ctx,
                    definitions,
                    def_spans,
                    false,
                )
                .or_else(|| {
                    // Elysia 3rd-arg schema/hook object: `app.post('/orders', createOrder, { body })`.
                    (last_arg.kind() == "object" && arg_nodes.len() >= 3)
                        .then(|| {
                            js_handler_id(arg_nodes[1], node, js_ctx, definitions, def_spans, true)
                        })
                        .flatten()
                });
                let Some(handler_id) = handler_id else {
                    return;
                };
                if let Some(normalized) = join_route_paths(&prefix, raw_route) {
                    push_server_route(method, normalized, handler_id, routes, seen_routes);
                }
            }
        }
        Grammar::JavaScript if node.kind() == "method_definition" => {
            // NestJS `@Controller('/api')` + `@Get(':id')` / `@Post()` / `@All()`
            let Some(class_prefix) = nestjs_class_prefix(node, source) else {
                return;
            };
            let Some(handler_id) = parent_symbol(def_spans, node.byte_range()) else {
                return;
            };
            let mut sib = node.prev_named_sibling();
            while let Some(prev) = sib {
                match prev.kind() {
                    "decorator" => {
                        if let Some((dec_name, sub)) = nestjs_decorator_call(prev, source) {
                            let method_opt = if dec_name == "All" {
                                Some(None)
                            } else {
                                HttpMethod::parse(dec_name).map(Some)
                            };
                            if let Some(method) = method_opt
                                && let Some(normalized) =
                                    join_route_paths(&class_prefix, sub.unwrap_or(""))
                            {
                                push_server_route(
                                    method,
                                    normalized,
                                    handler_id,
                                    routes,
                                    seen_routes,
                                );
                            }
                        }
                    }
                    "comment" => {}
                    _ => break,
                }
                sib = prev.prev_named_sibling();
            }
        }
        Grammar::Go if node.kind() == "call_expression" => {
            let Some(sel) = node
                .child_by_field_name("function")
                .filter(|f| f.kind() == "selector_expression")
            else {
                return;
            };
            let Some(field) = sel.child_by_field_name("field") else {
                return;
            };
            let method_name = text(field, source);
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let mut acur = args.walk();
            let arg_nodes: Vec<Node<'_>> = args.named_children(&mut acur).collect();

            // Go `net/http` client calls: `http.Get`, `http.Post`, `http.Head`,
            // `http.NewRequest`, `http.NewRequestWithContext`.
            if sel
                .child_by_field_name("operand")
                .is_some_and(|o| o.kind() == "identifier" && text(o, source) == "http")
            {
                if matches!(method_name, "Get" | "Post" | "Head")
                    && let Some(&arg0) = arg_nodes.first()
                    && let Some(raw) = route_literal(arg0, source)
                    && let Some(path) = normalize_route_template(raw)
                {
                    push_client_route(
                        HttpMethod::parse(method_name),
                        path,
                        parent_symbol(def_spans, node.byte_range()),
                        arg0.start_position().row + 1,
                        references,
                        seen_refs,
                    );
                    return;
                }
                if method_name == "NewRequest" && arg_nodes.len() >= 2 {
                    if let Some(raw) = route_literal(arg_nodes[1], source)
                        && let Some(path) = normalize_route_template(raw)
                    {
                        let method =
                            route_literal(arg_nodes[0], source).and_then(HttpMethod::parse);
                        push_client_route(
                            method,
                            path,
                            parent_symbol(def_spans, node.byte_range()),
                            arg_nodes[1].start_position().row + 1,
                            references,
                            seen_refs,
                        );
                    }
                    return;
                }
                if method_name == "NewRequestWithContext" && arg_nodes.len() >= 3 {
                    if let Some(raw) = route_literal(arg_nodes[2], source)
                        && let Some(path) = normalize_route_template(raw)
                    {
                        let method =
                            route_literal(arg_nodes[1], source).and_then(HttpMethod::parse);
                        push_client_route(
                            method,
                            path,
                            parent_symbol(def_spans, node.byte_range()),
                            arg_nodes[2].start_position().row + 1,
                            references,
                            seen_refs,
                        );
                    }
                    return;
                }
            }

            if arg_nodes.len() < 2 {
                return;
            }
            let last_arg = *arg_nodes.last().unwrap();
            // 3-arg explicit-method registrations: Gin `r.Handle("GET", "/path", h)`,
            // Echo/Fiber `e.Add("GET", "/path", h)`, Chi `r.Method("GET", "/path", h)` / `r.MethodFunc`.
            let (method, raw_path) =
                if matches!(method_name, "Handle" | "Add" | "Method" | "MethodFunc")
                    && arg_nodes.len() >= 3
                    && let Some(verb) = route_literal(arg_nodes[0], source)
                    && let Some(m) = HttpMethod::parse(verb)
                    && let Some(path_lit) = route_literal(arg_nodes[1], source)
                {
                    (Some(m), path_lit)
                } else {
                    let Some(raw_pattern) = route_literal(arg_nodes[0], source) else {
                        return;
                    };
                    if matches!(method_name, "HandleFunc" | "Handle") {
                        // Go 1.22+ `net/http` supports `"GET /api/orders/{id}"` patterns.
                        if let Some((verb, rest)) =
                            raw_pattern.trim().split_once(char::is_whitespace)
                            && let Some(m) = HttpMethod::parse(verb)
                        {
                            (Some(m), rest.trim())
                        } else {
                            (None, raw_pattern)
                        }
                    } else if matches!(method_name, "Any" | "All") {
                        (None, raw_pattern)
                    } else if matches!(
                        method_name,
                        "GET"
                            | "POST"
                            | "PUT"
                            | "PATCH"
                            | "DELETE"
                            | "HEAD"
                            | "OPTIONS"
                            | "Get"
                            | "Post"
                            | "Put"
                            | "Patch"
                            | "Delete"
                            | "Head"
                            | "Options"
                    ) {
                        (HttpMethod::parse(method_name), raw_pattern)
                    } else {
                        return;
                    }
                };
            let var_prefix = sel
                .child_by_field_name("operand")
                .map(|o| go_chain_prefix(o, prefixes, source))
                .unwrap_or_default();
            let block_prefix = go_enclosing_route_prefix(node, prefixes, source);
            let combined_prefix = if block_prefix.is_empty() {
                var_prefix
            } else if var_prefix.is_empty() {
                block_prefix
            } else {
                join_route_paths(&block_prefix, &var_prefix).unwrap_or(var_prefix)
            };
            if !raw_path.starts_with('/') && combined_prefix.is_empty() {
                return;
            }
            let FileTypeEnv::Go(go_env) = type_env else {
                return;
            };
            let go_ctx = GoCtx {
                source,
                imported_qualifiers,
                env: go_env,
            };
            let Some(handler_id) = go_handler_id(last_arg, node, go_ctx, definitions, def_spans)
            else {
                return;
            };
            if let Some(normalized) = join_route_paths(&combined_prefix, raw_path) {
                push_server_route(method, normalized, handler_id, routes, seen_routes);
            }
        }
        Grammar::Java if grammar == Grammar::Java && node.kind() == "method_declaration" => {
            let mut mcur = node.walk();
            let Some(mods) = node
                .named_children(&mut mcur)
                .find(|c| c.kind() == "modifiers")
            else {
                return;
            };
            let Some(handler_id) = parent_symbol(def_spans, node.byte_range()) else {
                return;
            };
            let class_prefix = java_spring_class_prefix(node, source);
            let mut jaxrs_methods = Vec::new();
            let mut jaxrs_sub: Option<&str> = None;
            let mut acur = mods.walk();
            for ann in mods.named_children(&mut acur) {
                if !matches!(ann.kind(), "annotation" | "marker_annotation") {
                    continue;
                }
                let Some(name_node) = ann.child_by_field_name("name") else {
                    continue;
                };
                let raw_name = text(name_node, source);
                let short = raw_name.rsplit('.').next().unwrap_or(raw_name);
                // JAX-RS `@Path` + `@GET`/`@POST`/etc.
                if short == "Path" && ann.kind() == "annotation" {
                    let (p, _) = java_annotation_route_args(ann, source);
                    jaxrs_sub = p;
                    continue;
                }
                if matches!(
                    short,
                    "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
                ) && let Some(m) = HttpMethod::parse(short)
                {
                    jaxrs_methods.push(m);
                    continue;
                }
                let direct_method = match short {
                    "GetMapping" => Some(HttpMethod::Get),
                    "PostMapping" => Some(HttpMethod::Post),
                    "PutMapping" => Some(HttpMethod::Put),
                    "PatchMapping" => Some(HttpMethod::Patch),
                    "DeleteMapping" => Some(HttpMethod::Delete),
                    "RequestMapping" => None,
                    _ => continue,
                };
                let (sub, explicit_methods) = if ann.kind() == "annotation" {
                    java_annotation_route_args(ann, source)
                } else {
                    (None, Vec::new())
                };
                let Some(normalized) = join_route_paths(&class_prefix, sub.unwrap_or("")) else {
                    continue;
                };
                if let Some(m) = direct_method {
                    push_server_route(Some(m), normalized, handler_id, routes, seen_routes);
                } else if explicit_methods.is_empty() {
                    push_server_route(None, normalized, handler_id, routes, seen_routes);
                } else {
                    for m in explicit_methods {
                        push_server_route(
                            Some(m),
                            normalized.clone(),
                            handler_id,
                            routes,
                            seen_routes,
                        );
                    }
                }
            }
            if !jaxrs_methods.is_empty()
                && let Some(normalized) = join_route_paths(&class_prefix, jaxrs_sub.unwrap_or(""))
            {
                for m in jaxrs_methods {
                    push_server_route(Some(m), normalized.clone(), handler_id, routes, seen_routes);
                }
            }
        }
        Grammar::CSharp if node.kind() == "method_declaration" => {
            let Some(handler_id) = parent_symbol(def_spans, node.byte_range()) else {
                return;
            };
            let class_prefix = csharp_aspnet_class_prefix(node, source);
            let mut explicit_route: Option<String> = None;
            let mut method_attrs: Vec<(HttpMethod, Option<String>)> = Vec::new();
            let mut ccur = node.walk();
            for list in node.named_children(&mut ccur) {
                if list.kind() != "attribute_list" {
                    continue;
                }
                let mut lcur = list.walk();
                for attr in list.named_children(&mut lcur) {
                    if attr.kind() != "attribute" {
                        continue;
                    }
                    let Some(name_node) = attr.child_by_field_name("name") else {
                        continue;
                    };
                    let raw = text(name_node, source);
                    let short = raw.rsplit(['.', ':']).next().unwrap_or(raw);
                    let short = short.strip_suffix("Attribute").unwrap_or(short);
                    if short == "Route" {
                        if let Some(s) = csharp_attr_first_string(attr, source) {
                            explicit_route = Some(s.to_owned());
                        }
                    } else if let Some(verb) = short.strip_prefix("Http")
                        && let Some(m) = HttpMethod::parse(verb)
                    {
                        method_attrs
                            .push((m, csharp_attr_first_string(attr, source).map(str::to_owned)));
                    }
                }
            }
            for (m, sub_opt) in method_attrs {
                let tmpl = sub_opt
                    .as_deref()
                    .or(explicit_route.as_deref())
                    .unwrap_or("");
                let normalized = if let Some(abs) = tmpl.strip_prefix("~/") {
                    join_route_paths("", abs)
                } else if tmpl.starts_with('/') {
                    normalize_route_template(tmpl)
                } else {
                    join_route_paths(&class_prefix, tmpl)
                };
                if let Some(path) = normalized {
                    push_server_route(Some(m), path, handler_id, routes, seen_routes);
                }
            }
        }
        Grammar::CSharp if node.kind() == "invocation_expression" => {
            // ASP.NET Minimal API: `app.MapGet("/api/orders/{id}", GetOrder)` / `api.MapPost(...)`.
            let Some(ma) = node
                .child_by_field_name("function")
                .filter(|f| f.kind() == "member_access_expression")
            else {
                return;
            };
            let Some(mname) = ma.child_by_field_name("name").map(|n| text(n, source)) else {
                return;
            };
            let Some(verb) = mname.strip_prefix("Map") else {
                return;
            };
            let Some(method) = HttpMethod::parse(verb) else {
                return;
            };
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let mut acur = args.walk();
            let arg_nodes: Vec<Node<'_>> = args.named_children(&mut acur).collect();
            if arg_nodes.len() < 2 {
                return;
            }
            let Some(raw_route) = csharp_arg_literal(arg_nodes[0], source) else {
                return;
            };
            let prefix = ma
                .child_by_field_name("expression")
                .filter(|e| e.kind() == "identifier")
                .and_then(|e| prefixes.server.get(text(e, source)))
                .map(String::as_str)
                .unwrap_or("");
            if !raw_route.starts_with('/') && prefix.is_empty() {
                return;
            }
            let handler_expr = arg_nodes[1].named_child(0).unwrap_or(arg_nodes[1]);
            let handler_id = match handler_expr.kind() {
                "identifier" => find_local_handler_def(definitions, text(handler_expr, source))
                    .or_else(|| parent_symbol(def_spans, node.byte_range())),
                _ => parent_symbol(def_spans, node.byte_range()),
            };
            if let (Some(hid), Some(normalized)) = (handler_id, join_route_paths(prefix, raw_route))
            {
                push_server_route(Some(method), normalized, hid, routes, seen_routes);
            }
        }
        Grammar::Php if node.kind() == "method_declaration" => {
            // Symfony PHP 8 `#[Route('/api/orders/{id}', methods: ['GET'])]`
            let Some(attrs) = node.child_by_field_name("attributes") else {
                return;
            };
            let Some(handler_id) = parent_symbol(def_spans, node.byte_range()) else {
                return;
            };
            let class_prefix = php_class_route_prefix(node, source);
            walk(attrs, |n| {
                if n.kind() != "attribute" {
                    return;
                }
                let Some((sub, methods)) = php_route_attr_info(n, source) else {
                    return;
                };
                let Some(normalized) = join_route_paths(&class_prefix, sub.unwrap_or("")) else {
                    return;
                };
                if methods.is_empty() {
                    push_server_route(None, normalized, handler_id, routes, seen_routes);
                } else {
                    for m in methods {
                        push_server_route(
                            Some(m),
                            normalized.clone(),
                            handler_id,
                            routes,
                            seen_routes,
                        );
                    }
                }
            });
        }
        Grammar::Php if node.kind() == "scoped_call_expression" => {
            // Laravel `Route::get('/api/orders/{id}', [OrderController::class, 'show'])`
            let Some(scope) = node.child_by_field_name("scope") else {
                return;
            };
            if scope.kind() != "name" || text(scope, source) != "Route" {
                return;
            }
            let Some(mname) = node.child_by_field_name("name").map(|n| text(n, source)) else {
                return;
            };
            let method_opt = if mname == "any" {
                Some(None)
            } else {
                HttpMethod::parse(mname).map(Some)
            };
            let Some(method) = method_opt else {
                return;
            };
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let mut acur = args.walk();
            let arg_nodes: Vec<Node<'_>> = args.named_children(&mut acur).collect();
            if arg_nodes.len() < 2 {
                return;
            }
            let mut a0cur = arg_nodes[0].walk();
            let Some(raw_route) = arg_nodes[0]
                .named_children(&mut a0cur)
                .find_map(|c| route_literal(c, source))
                .or_else(|| route_literal(arg_nodes[0], source))
            else {
                return;
            };
            let prefix = php_enclosing_laravel_prefix(node, source);
            let Some(normalized) = join_route_paths(&prefix, raw_route) else {
                return;
            };
            let mut handler_id = None;
            // Check `[OrderController::class, 'show']` array handler in same file.
            let mut a1cur = arg_nodes[1].walk();
            let handler_val = arg_nodes[1]
                .named_children(&mut a1cur)
                .next()
                .unwrap_or(arg_nodes[1]);
            if handler_val.kind() == "array_creation_expression" {
                let mut cls = None;
                let mut meth = None;
                walk(handler_val, |ch| {
                    if ch.kind() == "class_constant_access_expression"
                        && let Some(first) = ch.named_child(0)
                    {
                        let raw_cls = text(first, source);
                        cls = Some(raw_cls.rsplit('\\').next().unwrap_or(raw_cls));
                    } else if let Some(lit) = route_literal(ch, source) {
                        meth = Some(lit);
                    }
                });
                if let (Some(c), Some(m)) = (cls, meth) {
                    handler_id = find_member_handler_def(definitions, c, m);
                }
            }
            let Some(hid) = handler_id.or_else(|| parent_symbol(def_spans, node.byte_range()))
            else {
                return;
            };
            push_server_route(method, normalized, hid, routes, seen_routes);
        }
        Grammar::Ruby if node.kind() == "call" => {
            // Sinatra / Grape `get '/api/orders/:id' do ... end` inside a class/module/method.
            if node.child_by_field_name("receiver").is_some() {
                return;
            }
            let Some(mname) = node.child_by_field_name("method").map(|m| text(m, source)) else {
                return;
            };
            let Some(method) = HttpMethod::parse(mname) else {
                return;
            };
            if node.child_by_field_name("block").is_none() {
                return;
            }
            let Some(arg0) = node
                .child_by_field_name("arguments")
                .and_then(|a| a.named_child(0))
            else {
                return;
            };
            let Some(raw_route) = route_literal(arg0, source) else {
                return;
            };
            if !raw_route.starts_with('/') {
                return;
            }
            let Some(handler_id) = parent_symbol(def_spans, node.byte_range()) else {
                return;
            };
            if let Some(normalized) = normalize_route_template(raw_route) {
                push_server_route(Some(method), normalized, handler_id, routes, seen_routes);
            }
        }
        _ => {}
    }
}

const JS_TS_EXTENSIONS: &[&str] = &[".ts", ".tsx", ".js", ".jsx", ".mts", ".cts", ".mjs", ".cjs"];

fn strip_js_ts_extension(path: &str) -> &str {
    for &ext in JS_TS_EXTENSIONS {
        if let Some(stem) = path.strip_suffix(ext) {
            return stem;
        }
    }
    path
}

fn strip_js_query_and_hash(spec: &str) -> &str {
    let spec = spec.split_once('?').map_or(spec, |(head, _)| head);
    // Preserve leading `#` for Node subpath imports (`#utils/foo`).
    match spec.find('#') {
        Some(pos) if pos > 0 => &spec[..pos],
        _ => spec,
    }
}

fn collapse_js_slashes(spec: &str) -> String {
    let mut out = String::with_capacity(spec.len());
    let mut prev_slash = false;
    for ch in spec.chars() {
        let ch = if ch == '\\' { '/' } else { ch };
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out
}

/// Normalizes a JS/TS/TSX module specifier into a clean target path for
/// `Import.path`: strips query/hash fragments, collapses redundant `./` and
/// duplicate slashes, trims trailing slashes, and collapses barrel `/index`
/// (or `/index.<js/ts ext>`) suffixes while keeping leading `./` or `../` on
/// relative specifiers so `index.rs::import_target` resolves them directly.
fn normalize_js_import_path(raw: &str) -> Option<String> {
    let trimmed = strip_js_query_and_hash(raw.trim()).trim();
    if trimmed.is_empty() {
        return None;
    }
    let collapsed = collapse_js_slashes(trimmed);
    let mut normalized = collapsed.as_str();
    if normalized.len() > 1 {
        normalized = normalized.trim_end_matches('/');
    }
    if normalized.is_empty() {
        return None;
    }
    // Collapse redundant `./` segments: `././foo` -> `./foo`, `./foo/./bar` -> `./foo/bar`.
    let relative_dot = normalized.starts_with("./");
    let mut segments = Vec::new();
    for seg in normalized.split('/') {
        if seg == "." && !segments.is_empty() {
            continue;
        }
        segments.push(seg);
    }
    let mut cleaned = if relative_dot {
        let mut s = String::with_capacity(normalized.len());
        s.push('.');
        for seg in segments.into_iter().skip_while(|&seg| seg == ".") {
            s.push('/');
            s.push_str(seg);
        }
        s
    } else {
        segments.join("/")
    };
    // Normalize barrel `foo/index` and `foo/index.<ext>` to `foo` when the
    // parent stem has no dot (so `Path::extension` in `import_target` is not
    // fooled by a dotted directory name like `foo.v2`).
    if let Some((parent, tail)) = cleaned.rsplit_once('/')
        && strip_js_ts_extension(tail) == "index"
        && !matches!(parent, "" | "." | ".." | "@" | "~" | "#")
    {
        let last_dir = parent.rsplit('/').next().unwrap_or(parent);
        if !last_dir.contains('.') {
            cleaned.truncate(parent.len());
        }
    }
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Produces a normalized module stem from a JS/TS/TSX specifier: strips
/// leading `./` or path-alias prefixes (`@/`, `~/`, `#/`), collapses barrel
/// `/index` segments, and drops JS/TS file extensions.
pub fn normalize_js_module_stem(specifier: &str) -> String {
    let base = normalize_js_import_path(specifier).unwrap_or_else(|| specifier.trim().to_owned());
    let mut stem = base.as_str();
    while let Some(rest) = stem.strip_prefix("./") {
        stem = rest;
    }
    for alias_prefix in ["@/", "~/", "#/"] {
        if let Some(rest) = stem.strip_prefix(alias_prefix) {
            stem = rest;
            break;
        }
    }
    stem = strip_js_ts_extension(stem);
    if let Some(parent) = stem.strip_suffix("/index")
        && !parent.is_empty()
        && parent != ".."
    {
        stem = parent;
    }
    stem.to_owned()
}

fn static_js_specifier<'a>(node: Node<'_>, source: &'a str) -> Option<&'a str> {
    let raw = text(node, source);
    match node.kind() {
        "string" => literal(raw),
        "template_string" if !raw.contains("${") => literal(raw),
        _ => None,
    }
}

fn collect_js_import_bindings(
    node: Node<'_>,
    source: &str,
    bindings: &mut BTreeMap<String, String>,
    namespace: &mut Option<String>,
) {
    walk(node, |child| match child.kind() {
        "import_specifier" => {
            if let Some(name_node) = child.child_by_field_name("name") {
                let alias_node = child.child_by_field_name("alias").unwrap_or(name_node);
                let name_raw = text(name_node, source);
                let alias_raw = text(alias_node, source);
                let name = literal(name_raw).unwrap_or(name_raw);
                let alias = literal(alias_raw).unwrap_or(alias_raw);
                if !name.is_empty() && !alias.is_empty() {
                    bindings.insert(alias.to_owned(), name.to_owned());
                }
            }
        }
        "namespace_import" => {
            let mut cursor = child.walk();
            if let Some(ident) = child
                .named_children(&mut cursor)
                .find(|c| c.kind() == "identifier")
            {
                let name = text(ident, source);
                if !name.is_empty() {
                    *namespace = Some(name.to_owned());
                }
            }
        }
        "import_require_clause" => {
            let mut cursor = child.walk();
            if let Some(ident) = child
                .named_children(&mut cursor)
                .find(|c| c.kind() == "identifier")
            {
                let name = text(ident, source);
                if !name.is_empty() {
                    *namespace = Some(name.to_owned());
                }
            }
        }
        "import_clause" => {
            let mut cursor = child.walk();
            for clause_child in child.named_children(&mut cursor) {
                if clause_child.kind() == "identifier" {
                    let default_name = text(clause_child, source);
                    if !default_name.is_empty() {
                        bindings
                            .entry(default_name.to_owned())
                            .or_insert_with(|| default_name.to_owned());
                    }
                }
            }
        }
        _ => {}
    });
}

fn collect_js_export_bindings(
    node: Node<'_>,
    source: &str,
    bindings: &mut BTreeMap<String, String>,
    wildcard: &mut bool,
    namespace: &mut Option<String>,
) {
    let mut has_star = false;
    let mut top_cur = node.walk();
    for ch in node.children(&mut top_cur) {
        if ch.kind() == "*" {
            has_star = true;
        }
    }
    walk(node, |child| match child.kind() {
        "export_specifier" => {
            if let Some(name_node) = child.child_by_field_name("name") {
                let alias_node = child.child_by_field_name("alias").unwrap_or(name_node);
                let name_raw = text(name_node, source);
                let alias_raw = text(alias_node, source);
                let name = literal(name_raw).unwrap_or(name_raw);
                let alias = literal(alias_raw).unwrap_or(alias_raw);
                if !name.is_empty() && !alias.is_empty() {
                    bindings.insert(alias.to_owned(), name.to_owned());
                }
            }
        }
        "namespace_export" => {
            let mut cursor = child.walk();
            if let Some(ident) = child
                .named_children(&mut cursor)
                .find(|c| matches!(c.kind(), "identifier" | "string"))
            {
                let raw = text(ident, source);
                let name = literal(raw).unwrap_or(raw);
                if !name.is_empty() {
                    *namespace = Some(name.to_owned());
                }
            }
        }
        _ => {}
    });
    if has_star && namespace.is_none() {
        *wildcard = true;
    }
}

fn collect_cjs_require_bindings(
    call_node: Node<'_>,
    source: &str,
    bindings: &mut BTreeMap<String, String>,
    namespace: &mut Option<String>,
) {
    let Some(parent) = call_node.parent() else {
        return;
    };
    if parent.kind() != "variable_declarator"
        || parent.child_by_field_name("value") != Some(call_node)
    {
        return;
    }
    let Some(lhs) = parent.child_by_field_name("name") else {
        return;
    };
    if lhs.kind() == "identifier" {
        let name = text(lhs, source);
        if !name.is_empty() {
            *namespace = Some(name.to_owned());
        }
        return;
    }
    if lhs.kind() != "object_pattern" {
        return;
    }
    let mut cursor = lhs.walk();
    for item in lhs.named_children(&mut cursor) {
        match item.kind() {
            "shorthand_property_identifier_pattern" => {
                let name = text(item, source);
                if !name.is_empty() {
                    bindings.insert(name.to_owned(), name.to_owned());
                }
            }
            "pair_pattern" => {
                if let Some(key) = item.child_by_field_name("key")
                    && let Some(value) = item.child_by_field_name("value")
                    && value.kind() == "identifier"
                {
                    let key_raw = text(key, source);
                    let key_name = literal(key_raw).unwrap_or(key_raw);
                    let alias = text(value, source);
                    if !key_name.is_empty() && !alias.is_empty() {
                        bindings.insert(alias.to_owned(), key_name.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
}

fn go_default_package_name(import_path: &str) -> Option<String> {
    let trimmed = import_path.trim_end_matches('/');
    let mut parts = trimmed.rsplit('/');
    let last = parts.next()?;
    let chosen = if last.len() >= 2
        && last.starts_with('v')
        && last[1..].bytes().all(|b| b.is_ascii_digit())
    {
        parts.next().unwrap_or(last)
    } else {
        last
    };
    let clean = chosen.rsplit(['-', '.']).next().unwrap_or(chosen);
    (!clean.is_empty()).then(|| clean.to_owned())
}

fn collect_module_imports(
    grammar: Grammar,
    kind: &str,
    node: Node<'_>,
    source: &str,
    out: &mut Vec<Import>,
) {
    let line = node.start_position().row + 1;
    if grammar.family() == Grammar::JavaScript {
        let mut bindings = BTreeMap::new();
        let mut reexport = false;
        let mut wildcard = false;
        let mut namespace = None;
        let raw = match kind {
            "import_statement" => {
                let Some(source_node) = node.child_by_field_name("source").or_else(|| {
                    let mut cursor = node.walk();
                    node.named_children(&mut cursor)
                        .find(|child| child.kind() == "import_require_clause")
                        .and_then(|clause| clause.child_by_field_name("source"))
                }) else {
                    return;
                };
                let Some(raw) = static_js_specifier(source_node, source) else {
                    return;
                };
                collect_js_import_bindings(node, source, &mut bindings, &mut namespace);
                raw
            }
            "export_statement" => {
                let Some(source_node) = node.child_by_field_name("source") else {
                    return;
                };
                let Some(raw) = static_js_specifier(source_node, source) else {
                    return;
                };
                reexport = true;
                collect_js_export_bindings(
                    node,
                    source,
                    &mut bindings,
                    &mut wildcard,
                    &mut namespace,
                );
                raw
            }
            "call_expression" => {
                let Some(func) = node.child_by_field_name("function") else {
                    return;
                };
                let is_dynamic_import = func.kind() == "import";
                let is_require = !is_dynamic_import
                    && func.kind() == "identifier"
                    && text(func, source) == "require";
                if !is_dynamic_import && !is_require {
                    return;
                }
                let Some(arg) = node
                    .child_by_field_name("arguments")
                    .and_then(|a| a.named_child(0))
                else {
                    return;
                };
                let Some(raw) = static_js_specifier(arg, source) else {
                    return;
                };
                if is_require {
                    collect_cjs_require_bindings(node, source, &mut bindings, &mut namespace);
                }
                raw
            }
            _ => return,
        };
        if let Some(path) = normalize_js_import_path(raw) {
            out.push(Import {
                path,
                line,
                bindings,
                reexport,
                wildcard,
                namespace,
            });
        }
    } else if grammar == Grammar::Python && kind == "import_from_statement" {
        let Some(module) = node.child_by_field_name("module_name") else {
            return;
        };
        let mut bindings = BTreeMap::new();
        let mut cursor = node.walk();
        for child in node.children_by_field_name("name", &mut cursor) {
            let name = child.child_by_field_name("name").unwrap_or(child);
            let alias = child.child_by_field_name("alias").unwrap_or(name);
            bindings.insert(
                text(alias, source).to_owned(),
                text(name, source).to_owned(),
            );
        }
        let mut wcur = node.walk();
        let wildcard = node
            .named_children(&mut wcur)
            .any(|child| child.kind() == "wildcard_import");
        out.push(Import {
            path: text(module, source).to_owned(),
            line,
            bindings,
            reexport: false,
            wildcard,
            namespace: None,
        });
    } else if grammar == Grammar::Python && kind == "import_statement" {
        let mut cursor = node.walk();
        for child in node.children_by_field_name("name", &mut cursor) {
            match child.kind() {
                "aliased_import" => {
                    if let Some(name) = child.child_by_field_name("name")
                        && let Some(alias) = child.child_by_field_name("alias")
                    {
                        let mod_path = text(name, source).trim();
                        let alias_name = text(alias, source).trim();
                        if !mod_path.is_empty() && !alias_name.is_empty() {
                            out.push(Import {
                                path: mod_path.to_owned(),
                                line,
                                bindings: BTreeMap::new(),
                                reexport: false,
                                wildcard: false,
                                namespace: Some(alias_name.to_owned()),
                            });
                        }
                    }
                }
                "dotted_name" => {
                    let mod_path = text(child, source).trim();
                    if !mod_path.is_empty() {
                        out.push(Import {
                            path: mod_path.to_owned(),
                            line,
                            bindings: BTreeMap::new(),
                            reexport: false,
                            wildcard: false,
                            namespace: Some(mod_path.to_owned()),
                        });
                    }
                }
                _ => {}
            }
        }
    } else if grammar == Grammar::Go && kind == "import_spec" {
        let Some(path_node) = node.child_by_field_name("path") else {
            return;
        };
        let Some(raw_path) = literal(text(path_node, source)) else {
            return;
        };
        if raw_path.is_empty() {
            return;
        }
        let (wildcard, namespace) = match node.child_by_field_name("name") {
            Some(n) if n.kind() == "blank_identifier" => (false, None),
            Some(n) if n.kind() == "dot" => (true, None),
            Some(n) => (false, Some(text(n, source).to_owned())),
            None => (false, go_default_package_name(raw_path)),
        };
        out.push(Import {
            path: raw_path.to_owned(),
            line,
            bindings: BTreeMap::new(),
            reexport: false,
            wildcard,
            namespace,
        });
    } else if grammar == Grammar::Ruby && kind == "call" {
        if node.child_by_field_name("receiver").is_some() {
            return;
        }
        if node
            .child_by_field_name("method")
            .is_none_or(|m| text(m, source) != "require_relative")
        {
            return;
        }
        let Some(arg) = node
            .child_by_field_name("arguments")
            .and_then(|a| a.named_child(0))
        else {
            return;
        };
        if arg.kind() != "string" {
            return;
        }
        let mut has_interp = false;
        walk(arg, |ch| {
            if ch.kind() == "interpolation" {
                has_interp = true;
            }
        });
        if has_interp {
            return;
        }
        if let Some(raw_path) = literal(text(arg, source))
            && !raw_path.is_empty()
        {
            out.push(Import {
                path: raw_path.to_owned(),
                line,
                bindings: BTreeMap::new(),
                reexport: false,
                wildcard: true,
                namespace: None,
            });
        }
    } else if matches!(grammar, Grammar::C | Grammar::Cpp | Grammar::ObjectiveC)
        && kind == "preproc_include"
    {
        if let Some(path) = node
            .child_by_field_name("path")
            .and_then(|p| literal(text(p, source)))
        {
            out.push(Import {
                path: path.to_owned(),
                line,
                bindings: BTreeMap::new(),
                reexport: false,
                wildcard: true,
                namespace: None,
            });
        }
    } else if grammar == Grammar::Zig {
        if kind == "variable_declaration"
            && let Some((vname, _, Some(init), is_pub)) = zig_var_decl_parts(node, source)
            && let Some((path, member)) = zig_extract_import_expr(init, source)
        {
            let mut bindings = BTreeMap::new();
            let namespace = if let Some(member_name) = member {
                bindings.insert(vname.to_owned(), member_name.to_owned());
                None
            } else {
                Some(vname.to_owned())
            };
            out.push(Import {
                path: path.to_owned(),
                line,
                bindings,
                reexport: is_pub,
                wildcard: false,
                namespace,
            });
        } else if kind == "using_namespace_declaration" {
            let mut cur = node.walk();
            let mut is_pub = false;
            let mut expr = None;
            for ch in node.children(&mut cur) {
                if ch.kind() == "pub" {
                    is_pub = true;
                } else if ch.is_named() {
                    expr = Some(ch);
                }
            }
            if let Some(expr) = expr
                && let Some((path, None)) = zig_extract_import_expr(expr, source)
            {
                out.push(Import {
                    path: path.to_owned(),
                    line,
                    bindings: BTreeMap::new(),
                    reexport: is_pub,
                    wildcard: true,
                    namespace: None,
                });
            }
        } else if kind == "builtin_function"
            && let Some((path, None)) = zig_extract_import_expr(node, source)
        {
            let handled_by_parent = node.parent().is_some_and(|p| {
                matches!(
                    p.kind(),
                    "variable_declaration" | "using_namespace_declaration"
                ) || (p.kind() == "field_expression"
                    && p.parent()
                        .is_some_and(|gp| gp.kind() == "variable_declaration"))
            });
            if !handled_by_parent {
                out.push(Import {
                    path: path.to_owned(),
                    line,
                    bindings: BTreeMap::new(),
                    reexport: false,
                    wildcard: false,
                    namespace: None,
                });
            }
        }
    } else if grammar == Grammar::Elixir && kind == "call" {
        if let Some(directive) = elixir_parse_directive(node, source) {
            match directive {
                ElixirDirective::Aliases(entries) => {
                    for (short, full) in entries {
                        let mut bindings = BTreeMap::new();
                        bindings.insert(short, full.clone());
                        out.push(Import {
                            path: full,
                            line,
                            bindings,
                            reexport: false,
                            wildcard: false,
                            namespace: None,
                        });
                    }
                }
                ElixirDirective::Import {
                    module,
                    only,
                    has_only,
                } => {
                    let mut bindings = BTreeMap::new();
                    for f in only {
                        bindings.insert(f.clone(), f);
                    }
                    out.push(Import {
                        path: module,
                        line,
                        bindings,
                        reexport: false,
                        wildcard: !has_only,
                        namespace: None,
                    });
                }
                ElixirDirective::ModuleRef(module) => {
                    out.push(Import {
                        path: module,
                        line,
                        bindings: BTreeMap::new(),
                        reexport: false,
                        wildcard: false,
                        namespace: None,
                    });
                }
            }
        }
    } else if grammar == Grammar::Julia
        && kind == "call_expression"
        && node
            .named_child(0)
            .is_some_and(|n| text(n, source) == "include")
    {
        if let Some(argument) = node.named_child(1).and_then(|a| a.named_child(0))
            && argument.kind() == "string_literal"
            && let Some(path) = literal(text(argument, source))
        {
            out.push(Import {
                path: path.to_owned(),
                line,
                bindings: BTreeMap::new(),
                reexport: false,
                wildcard: false,
                namespace: None,
            });
        }
    } else if grammar == Grammar::Hcl
        && kind == "block"
        && let Some((path, hcl_line)) = hcl_module_source(node, source)
    {
        out.push(Import {
            path: path.to_owned(),
            line: hcl_line,
            bindings: BTreeMap::new(),
            reexport: false,
            wildcard: false,
            namespace: None,
        });
    }
}

// ---------------------------------------------------------------------------
// PostgreSQL dollar-quoted FUNCTION / PROCEDURE support
// ---------------------------------------------------------------------------

struct SqlDollarRoutine {
    kind: &'static str,
    name: String,
    full_range: std::ops::Range<usize>,
    name_range: std::ops::Range<usize>,
    header_end: usize,
    body_content_range: std::ops::Range<usize>,
    start_line: usize,
    end_line: usize,
    decl_line: usize,
    body_start_line: usize,
}

fn line_at_offset(source: &str, offset: usize) -> usize {
    source
        .as_bytes()
        .get(..offset)
        .unwrap_or(source.as_bytes())
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Parses a PostgreSQL dollar-quote delimiter starting at `pos` (`$$` or
/// `$tag$` where `tag` matches `[A-Za-z_][A-Za-z0-9_]*`). Positional params
/// like `$1` are rejected because tags cannot begin with an ASCII digit.
fn parse_dollar_tag(bytes: &[u8], pos: usize) -> Option<&[u8]> {
    if bytes.get(pos) != Some(&b'$') {
        return None;
    }
    let mut i = pos + 1;
    if bytes.get(i) == Some(&b'$') {
        return Some(&bytes[pos..=i]);
    }
    let first = *bytes.get(i)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    i += 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'$' {
            return Some(&bytes[pos..=i]);
        }
        if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        i += 1;
    }
    None
}

fn skip_sql_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
        } else if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
        } else {
            break;
        }
    }
    i
}

fn skip_sql_single_quoted(bytes: &[u8], start: usize, escape_backslash: bool) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        let b = bytes[i];
        if escape_backslash && b == b'\\' {
            i = (i + 2).min(len);
        } else if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    len
}

fn skip_sql_quoted_ident(bytes: &[u8], start: usize, quote: u8) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    len
}

fn read_sql_word(source: &str, pos: usize) -> Option<(&str, usize)> {
    let bytes = source.as_bytes();
    let first = *bytes.get(pos)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut end = pos + 1;
    while let Some(&b) = bytes.get(end) {
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
            end += 1;
        } else {
            break;
        }
    }
    Some((&source[pos..end], end))
}

fn read_sql_ident_part(source: &str, pos: usize) -> Option<usize> {
    let bytes = source.as_bytes();
    match *bytes.get(pos)? {
        b'"' => Some(skip_sql_quoted_ident(bytes, pos, b'"')),
        b'`' => Some(skip_sql_quoted_ident(bytes, pos, b'`')),
        b if b.is_ascii_alphabetic() || b == b'_' => read_sql_word(source, pos).map(|(_, end)| end),
        _ => None,
    }
}

fn read_sql_object_reference(
    source: &str,
    start: usize,
) -> Option<(std::ops::Range<usize>, usize)> {
    let bytes = source.as_bytes();
    let mut end = read_sql_ident_part(source, start)?;
    loop {
        let dot = skip_sql_ws_and_comments(bytes, end);
        if bytes.get(dot) != Some(&b'.') {
            break;
        }
        let next = skip_sql_ws_and_comments(bytes, dot + 1);
        let Some(next_end) = read_sql_ident_part(source, next) else {
            break;
        };
        end = next_end;
    }
    Some((start..end, end))
}

fn is_sql_top_level_starter(word: &str) -> bool {
    word.eq_ignore_ascii_case("CREATE")
        || word.eq_ignore_ascii_case("ALTER")
        || word.eq_ignore_ascii_case("DROP")
        || word.eq_ignore_ascii_case("GRANT")
        || word.eq_ignore_ascii_case("REVOKE")
        || word.eq_ignore_ascii_case("SELECT")
        || word.eq_ignore_ascii_case("INSERT")
        || word.eq_ignore_ascii_case("UPDATE")
        || word.eq_ignore_ascii_case("DELETE")
        || word.eq_ignore_ascii_case("BEGIN")
        || word.eq_ignore_ascii_case("COMMIT")
        || word.eq_ignore_ascii_case("COMMENT")
}

/// Scans PostgreSQL `CREATE [OR REPLACE] FUNCTION/PROCEDURE ... AS $tag$ ... $tag$`
/// routines so their symbol spans cover the complete dollar-quoted body and
/// trailing clauses (never cutting off at internal semicolons).
fn scan_sql_dollar_routines(source: &str) -> Vec<SqlDollarRoutine> {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut routines = Vec::new();
    let mut i = 0usize;
    while i < len {
        i = skip_sql_ws_and_comments(bytes, i);
        if i >= len {
            break;
        }
        let b = bytes[i];
        if b == b'\'' {
            i = skip_sql_single_quoted(bytes, i, false);
            continue;
        }
        if matches!(b, b'e' | b'E') && bytes.get(i + 1) == Some(&b'\'') {
            i = skip_sql_single_quoted(bytes, i + 1, true);
            continue;
        }
        if b == b'"' || b == b'`' {
            i = skip_sql_quoted_ident(bytes, i, b);
            continue;
        }
        if b == b'$'
            && let Some(tag_bytes) = parse_dollar_tag(bytes, i)
            && let Ok(tag) = std::str::from_utf8(tag_bytes)
        {
            let body_start = i + tag.len();
            i = source[body_start..]
                .find(tag)
                .map_or(len, |rel| body_start + rel + tag.len());
            continue;
        }
        let Some((word, next)) = read_sql_word(source, i) else {
            i += source[i..].chars().next().map_or(1, char::len_utf8);
            continue;
        };
        if !word.eq_ignore_ascii_case("CREATE") {
            i = next;
            continue;
        }
        let create_start = i;
        let mut cur = skip_sql_ws_and_comments(bytes, next);
        if let Some((w, after_or)) = read_sql_word(source, cur)
            && w.eq_ignore_ascii_case("OR")
        {
            let after_ws = skip_sql_ws_and_comments(bytes, after_or);
            if let Some((w2, after_replace)) = read_sql_word(source, after_ws)
                && w2.eq_ignore_ascii_case("REPLACE")
            {
                cur = skip_sql_ws_and_comments(bytes, after_replace);
            }
        }
        let Some((kind_word, after_kind)) = read_sql_word(source, cur) else {
            i = next;
            continue;
        };
        let kind = if kind_word.eq_ignore_ascii_case("FUNCTION") {
            "function"
        } else if kind_word.eq_ignore_ascii_case("PROCEDURE") {
            "procedure"
        } else {
            i = after_kind;
            continue;
        };
        cur = skip_sql_ws_and_comments(bytes, after_kind);
        // Optional `IF NOT EXISTS`.
        if let Some((w, after_if)) = read_sql_word(source, cur)
            && w.eq_ignore_ascii_case("IF")
        {
            let p1 = skip_sql_ws_and_comments(bytes, after_if);
            if let Some((w2, after_not)) = read_sql_word(source, p1)
                && w2.eq_ignore_ascii_case("NOT")
            {
                let p2 = skip_sql_ws_and_comments(bytes, after_not);
                if let Some((w3, after_exists)) = read_sql_word(source, p2)
                    && w3.eq_ignore_ascii_case("EXISTS")
                {
                    cur = skip_sql_ws_and_comments(bytes, after_exists);
                }
            }
        }
        let Some((name_range, after_name)) = read_sql_object_reference(source, cur) else {
            i = after_kind;
            continue;
        };
        // Scan header until a top-level dollar-quoted body or statement end.
        let mut scan = after_name;
        let mut paren_depth = 0usize;
        let mut found_body = None;
        while scan < len {
            scan = skip_sql_ws_and_comments(bytes, scan);
            if scan >= len {
                break;
            }
            let ch = bytes[scan];
            match ch {
                b'(' => {
                    paren_depth += 1;
                    scan += 1;
                }
                b')' => {
                    paren_depth = paren_depth.saturating_sub(1);
                    scan += 1;
                }
                b';' if paren_depth == 0 => break,
                b'\'' => {
                    scan = skip_sql_single_quoted(bytes, scan, false);
                }
                b'e' | b'E' if bytes.get(scan + 1) == Some(&b'\'') => {
                    scan = skip_sql_single_quoted(bytes, scan + 1, true);
                }
                b'"' | b'`' => {
                    scan = skip_sql_quoted_ident(bytes, scan, ch);
                }
                b'$' if paren_depth == 0 => {
                    if let Some(tag_bytes) = parse_dollar_tag(bytes, scan)
                        && let Ok(tag) = std::str::from_utf8(tag_bytes)
                    {
                        let body_start = scan + tag.len();
                        if let Some(rel_close) = source[body_start..].find(tag) {
                            let body_end = body_start + rel_close;
                            let close_end = body_end + tag.len();
                            found_body = Some((scan, body_start, body_end, close_end));
                        }
                        break;
                    }
                    scan += 1;
                }
                _ => {
                    if let Some((_, w_end)) = read_sql_word(source, scan) {
                        scan = w_end;
                    } else {
                        scan += source[scan..].chars().next().map_or(1, char::len_utf8);
                    }
                }
            }
        }
        let Some((open_tag_start, body_start, body_end, close_end)) = found_body else {
            i = after_name;
            continue;
        };
        // Scan trailing routine attributes (e.g. `LANGUAGE plpgsql`, `STABLE`,
        // `SECURITY DEFINER`, `SET search_path = ...`) up to `;`.
        let mut tail = close_end;
        let mut last_end = close_end;
        let mut tail_parens = 0usize;
        while tail < len {
            tail = skip_sql_ws_and_comments(bytes, tail);
            if tail >= len {
                break;
            }
            let ch = bytes[tail];
            if ch == b';' && tail_parens == 0 {
                last_end = tail + 1;
                break;
            }
            if ch == b'(' {
                tail_parens += 1;
                tail += 1;
                last_end = tail;
            } else if ch == b')' {
                tail_parens = tail_parens.saturating_sub(1);
                tail += 1;
                last_end = tail;
            } else if ch == b'\'' {
                tail = skip_sql_single_quoted(bytes, tail, false);
                last_end = tail;
            } else if ch == b'"' || ch == b'`' {
                tail = skip_sql_quoted_ident(bytes, tail, ch);
                last_end = tail;
            } else if let Some((w, w_end)) = read_sql_word(source, tail) {
                if tail_parens == 0 && is_sql_top_level_starter(w) {
                    break;
                }
                tail = w_end;
                last_end = w_end;
            } else {
                tail += source[tail..].chars().next().map_or(1, char::len_utf8);
                last_end = tail;
            }
        }
        let header_end = create_start + source[create_start..open_tag_start].trim_end().len();
        let name = sql_name(&source[name_range.clone()]);
        let start_line = line_at_offset(source, create_start);
        let end_line = line_at_offset(source, last_end.saturating_sub(1));
        let decl_line = line_at_offset(source, name_range.start);
        let body_start_line = line_at_offset(source, body_start);
        routines.push(SqlDollarRoutine {
            kind,
            name,
            full_range: create_start..last_end,
            name_range,
            header_end,
            body_content_range: body_start..body_end,
            start_line,
            end_line,
            decl_line,
            body_start_line,
        });
        i = last_end;
    }
    routines
}

/// Replaces each dollar-quoted routine's interior with equal-byte-length
/// `SELECT 1` + spaces (preserving every `\n` and `\r`) so `tree-sitter-sequel`
/// parses surrounding DDL without getting stuck on PL/pgSQL syntax.
fn mask_sql_dollar_bodies(source: &str, routines: &[SqlDollarRoutine]) -> Option<String> {
    let mut buf = source.as_bytes().to_vec();
    let mut modified = false;
    for routine in routines {
        let range = routine.body_content_range.clone();
        if range.len() < 8 {
            continue;
        }
        let slice = &mut buf[range];
        // Find a contiguous non-newline span of >= 8 bytes for `SELECT 1`.
        let mut placed = false;
        let mut run_start = 0usize;
        for idx in 0..=slice.len() {
            let is_nl = idx == slice.len() || matches!(slice[idx], b'\n' | b'\r');
            if is_nl {
                if !placed && idx - run_start >= 8 {
                    slice[run_start..run_start + 8].copy_from_slice(b"SELECT 1");
                    for b in &mut slice[run_start + 8..idx] {
                        *b = b' ';
                    }
                    placed = true;
                } else {
                    for b in &mut slice[run_start..idx] {
                        *b = b' ';
                    }
                }
                run_start = idx + 1;
            }
        }
        if !placed {
            // Fallback: place `SELECT` and `1` across separate short lines.
            let mut s_placed = false;
            let mut one_placed = false;
            let mut r_start = 0usize;
            for idx in 0..=slice.len() {
                let is_nl = idx == slice.len() || matches!(slice[idx], b'\n' | b'\r');
                if is_nl {
                    let span = idx - r_start;
                    if !s_placed && span >= 6 {
                        slice[r_start..r_start + 6].copy_from_slice(b"SELECT");
                        s_placed = true;
                    } else if s_placed && !one_placed && span >= 1 {
                        slice[r_start] = b'1';
                        one_placed = true;
                    }
                    r_start = idx + 1;
                }
            }
            if !(s_placed && one_placed) {
                // Restore original bytes for this routine if too narrow.
                buf[routine.body_content_range.clone()]
                    .copy_from_slice(&source.as_bytes()[routine.body_content_range.clone()]);
                continue;
            }
        }
        modified = true;
    }
    modified.then(|| String::from_utf8(buf).expect("ASCII masking preserves UTF-8"))
}

fn merge_sql_dollar_routines(
    definitions: &mut Vec<Definition>,
    spans: &mut Vec<(usize, usize)>,
    routines: &[SqlDollarRoutine],
) {
    // Drop any broken/partial Tree-sitter definitions strictly nested inside a
    // dollar-quoted routine body.
    let mut keep = vec![true; definitions.len()];
    for (idx, span) in spans.iter().enumerate() {
        for routine in routines {
            if span.0 > routine.full_range.start && span.1 <= routine.full_range.end {
                keep[idx] = false;
                break;
            }
        }
    }
    if keep.iter().any(|&k| !k) {
        let mut idx = 0;
        definitions.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });
        let mut idx = 0;
        spans.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });
    }
    let mut inserted = false;
    for routine in routines {
        let existing = spans.iter().position(|&(start, end)| {
            start == routine.full_range.start
                || (start <= routine.name_range.start && end >= routine.name_range.end)
        });
        if let Some(idx) = existing {
            let def = &mut definitions[idx];
            def.bytes = routine.full_range.clone();
            def.signature_start = routine.full_range.start;
            def.header_end = routine.header_end;
            def.start = routine.start_line;
            def.end = routine.end_line;
            def.declaration = routine.decl_line;
            spans[idx] = (routine.full_range.start, routine.full_range.end);
        } else {
            definitions.push(Definition {
                bytes: routine.full_range.clone(),
                signature_start: routine.full_range.start,
                header_end: routine.header_end,
                name: routine.name.clone(),
                path: routine.name.clone(),
                kind: routine.kind.to_owned(),
                start: routine.start_line,
                end: routine.end_line,
                declaration: routine.decl_line,
                test: false,
            });
            spans.push((routine.full_range.start, routine.full_range.end));
            inserted = true;
        }
    }
    if inserted {
        let mut order: Vec<usize> = (0..definitions.len()).collect();
        order.sort_by_key(|&i| (spans[i].0, std::cmp::Reverse(spans[i].1)));
        let old_defs = std::mem::take(definitions);
        let old_spans = std::mem::take(spans);
        let mut slots: Vec<Option<Definition>> = old_defs.into_iter().map(Some).collect();
        for i in order {
            definitions.push(slots[i].take().unwrap());
            spans.push(old_spans[i]);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SqlTokKind {
    Word,
    Quoted,
    Dot,
    LParen,
    RParen,
    Comma,
    Semi,
    Other,
}

struct SqlTok<'a> {
    kind: SqlTokKind,
    text: &'a str,
    start: usize,
    end: usize,
    line_offset: usize,
}

fn sql_create_type_is_enum(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .any(|child| matches!(child.kind(), "keyword_enum" | "enum_elements"))
}

fn tokenize_sql_body(body: &str) -> Vec<SqlTok<'_>> {
    let bytes = body.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let mut line_offset = 0usize;
    let count_newlines = |slice: &[u8]| slice.iter().filter(|&&b| b == b'\n').count();
    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                line_offset += 1;
            }
            i += 1;
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i = skip_sql_ws_and_comments(bytes, i);
            line_offset += count_newlines(&bytes[start..i]);
            continue;
        }
        if b == b'\'' {
            let start = i;
            let tok_line = line_offset;
            i = skip_sql_single_quoted(bytes, i, false);
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Other,
                text: &body[start..i],
                start,
                end: i,
                line_offset: tok_line,
            });
            continue;
        }
        if matches!(b, b'e' | b'E') && bytes.get(i + 1) == Some(&b'\'') {
            let start = i;
            let tok_line = line_offset;
            i = skip_sql_single_quoted(bytes, i + 1, true);
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Other,
                text: &body[start..i],
                start,
                end: i,
                line_offset: tok_line,
            });
            continue;
        }
        if b == b'$'
            && let Some(tag_bytes) = parse_dollar_tag(bytes, i)
            && let Ok(tag) = std::str::from_utf8(tag_bytes)
        {
            let start = i;
            let tok_line = line_offset;
            let inner = i + tag.len();
            i = body[inner..]
                .find(tag)
                .map_or(len, |rel| inner + rel + tag.len());
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Other,
                text: &body[start..i],
                start,
                end: i,
                line_offset: tok_line,
            });
            continue;
        }
        if b == b'"' || b == b'`' {
            let start = i;
            let tok_line = line_offset;
            i = skip_sql_quoted_ident(bytes, i, b);
            line_offset += count_newlines(&bytes[start..i]);
            tokens.push(SqlTok {
                kind: SqlTokKind::Quoted,
                text: &body[start..i],
                start,
                end: i,
                line_offset: tok_line,
            });
            continue;
        }
        if let Some((word, end)) = read_sql_word(body, i) {
            tokens.push(SqlTok {
                kind: SqlTokKind::Word,
                text: word,
                start: i,
                end,
                line_offset,
            });
            i = end;
            continue;
        }
        let step = body[i..].chars().next().map_or(1, char::len_utf8);
        let kind = if step == 1 {
            match b {
                b'.' => SqlTokKind::Dot,
                b'(' => SqlTokKind::LParen,
                b')' => SqlTokKind::RParen,
                b',' => SqlTokKind::Comma,
                b';' => SqlTokKind::Semi,
                _ => SqlTokKind::Other,
            }
        } else {
            SqlTokKind::Other
        };
        tokens.push(SqlTok {
            kind,
            text: &body[i..i + step],
            start: i,
            end: i + step,
            line_offset,
        });
        i += step;
    }
    tokens
}

fn upper_ascii_word<'a>(word: &str, buf: &'a mut [u8; 16]) -> Option<&'a str> {
    if word.len() > buf.len() || !word.is_ascii() {
        return None;
    }
    for (dst, src) in buf.iter_mut().zip(word.bytes()) {
        *dst = src.to_ascii_uppercase();
    }
    std::str::from_utf8(&buf[..word.len()]).ok()
}

fn is_non_table_sql_keyword(word: &str) -> bool {
    let mut buf = [0u8; 16];
    let Some(upper) = upper_ascii_word(word, &mut buf) else {
        return false;
    };
    matches!(
        upper,
        "SELECT"
            | "VALUES"
            | "LATERAL"
            | "ONLY"
            | "UNNEST"
            | "ROWS"
            | "TABLE"
            | "WHERE"
            | "SET"
            | "INTO"
            | "ON"
            | "USING"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "FOR"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "RETURNING"
            | "WINDOW"
            | "STDIN"
            | "STDOUT"
            | "PROGRAM"
            | "CURRENT"
            | "DEFAULT"
            | "NULL"
            | "TRUE"
            | "FALSE"
            | "END"
            | "THEN"
            | "ELSE"
            | "LOOP"
            | "BEGIN"
            | "RETURN"
            | "IF"
    )
}

fn is_from_clause_ender(word: &str) -> bool {
    let mut buf = [0u8; 16];
    let Some(upper) = upper_ascii_word(word, &mut buf) else {
        return false;
    };
    matches!(
        upper,
        "WHERE"
            | "JOIN"
            | "INNER"
            | "LEFT"
            | "RIGHT"
            | "FULL"
            | "OUTER"
            | "CROSS"
            | "NATURAL"
            | "GROUP"
            | "ORDER"
            | "HAVING"
            | "LIMIT"
            | "OFFSET"
            | "FETCH"
            | "FOR"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "WINDOW"
            | "SET"
            | "INTO"
            | "RETURNING"
            | "ON"
            | "USING"
            | "VALUES"
            | "END"
            | "THEN"
            | "ELSE"
            | "LOOP"
    )
}

fn read_tok_object_ref_span(
    tokens: &[SqlTok<'_>],
    start: usize,
) -> Option<(String, usize, std::ops::Range<usize>, usize)> {
    let first = tokens.get(start)?;
    if !matches!(first.kind, SqlTokKind::Word | SqlTokKind::Quoted) {
        return None;
    }
    if first.kind == SqlTokKind::Word && is_non_table_sql_keyword(first.text) {
        return None;
    }
    let line_offset = first.line_offset;
    let byte_start = first.start;
    let mut byte_end = first.end;
    let mut name = sql_name(first.text);
    let mut idx = start + 1;
    while tokens.get(idx).is_some_and(|t| t.kind == SqlTokKind::Dot) {
        let Some(next) = tokens.get(idx + 1) else {
            break;
        };
        if !matches!(next.kind, SqlTokKind::Word | SqlTokKind::Quoted) {
            break;
        }
        name.push('.');
        name.push_str(&sql_name_cow(next.text));
        byte_end = next.end;
        idx += 2;
    }
    Some((name, line_offset, byte_start..byte_end, idx))
}

/// Extracts table (`Kind::Data`) and routine call (`Kind::Call`) references
/// inside a PostgreSQL dollar-quoted function or procedure body, skipping
/// comments, string literals, CTEs, `FOR/DO UPDATE`, `IS DISTINCT FROM`,
/// `EXTRACT(... FROM ...)`, and table-valued functions.
fn extract_sql_body_refs(body: &str, body_start_line: usize) -> Vec<(Kind, String, usize)> {
    let tokens = tokenize_sql_body(body);
    extract_sql_query_refs_from_tokens(&tokens, body_start_line, true)
        .into_iter()
        .map(|(kind, name, line, _)| (kind, name, line))
        .collect()
}

fn extract_sql_query_refs_from_tokens(
    tokens: &[SqlTok<'_>],
    base_line: usize,
    include_body_calls: bool,
) -> Vec<(Kind, String, usize, std::ops::Range<usize>)> {
    let mut ctes: HashSet<String> = HashSet::new();
    // Pre-scan CTE names (`WITH [RECURSIVE] name [(cols)] AS (`).
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i].kind == SqlTokKind::Word && tokens[i].text.eq_ignore_ascii_case("WITH") {
            let mut j = i + 1;
            if tokens.get(j).is_some_and(|t| {
                t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case("RECURSIVE")
            }) {
                j += 1;
            }
            while let Some(cte) = tokens.get(j) {
                if !matches!(cte.kind, SqlTokKind::Word | SqlTokKind::Quoted) {
                    break;
                }
                let cte_name = sql_name(cte.text);
                j += 1;
                // Optional column list `(col1, col2)`
                if tokens.get(j).is_some_and(|t| t.kind == SqlTokKind::LParen) {
                    let mut depth = 1usize;
                    j += 1;
                    while j < tokens.len() && depth > 0 {
                        match tokens[j].kind {
                            SqlTokKind::LParen => depth += 1,
                            SqlTokKind::RParen => depth -= 1,
                            _ => {}
                        }
                        j += 1;
                    }
                }
                if tokens.get(j).is_some_and(|t| {
                    t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case("AS")
                }) {
                    j += 1;
                    // Optional `[NOT] MATERIALIZED`
                    if tokens.get(j).is_some_and(|t| {
                        t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case("NOT")
                    }) {
                        j += 1;
                    }
                    if tokens.get(j).is_some_and(|t| {
                        t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case("MATERIALIZED")
                    }) {
                        j += 1;
                    }
                    if tokens.get(j).is_some_and(|t| t.kind == SqlTokKind::LParen) {
                        ctes.insert(cte_name);
                        let mut depth = 1usize;
                        j += 1;
                        while j < tokens.len() && depth > 0 {
                            match tokens[j].kind {
                                SqlTokKind::LParen => depth += 1,
                                SqlTokKind::RParen => depth -= 1,
                                _ => {}
                            }
                            j += 1;
                        }
                        if tokens.get(j).is_some_and(|t| t.kind == SqlTokKind::Comma) {
                            j += 1;
                            continue;
                        }
                    }
                }
                break;
            }
        }
        i += 1;
    }

    let mut refs = Vec::new();
    let mut non_table_from_depths: Vec<usize> = Vec::new();
    let mut paren_depth = 0usize;
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = &tokens[idx];
        match tok.kind {
            SqlTokKind::LParen => {
                paren_depth += 1;
                if idx > 0 && tokens[idx - 1].kind == SqlTokKind::Word {
                    let prev = tokens[idx - 1].text;
                    if prev.eq_ignore_ascii_case("EXTRACT")
                        || prev.eq_ignore_ascii_case("TRIM")
                        || prev.eq_ignore_ascii_case("SUBSTRING")
                        || prev.eq_ignore_ascii_case("OVERLAY")
                    {
                        non_table_from_depths.push(paren_depth);
                    }
                }
                idx += 1;
                continue;
            }
            SqlTokKind::RParen => {
                if non_table_from_depths.last() == Some(&paren_depth) {
                    non_table_from_depths.pop();
                }
                paren_depth = paren_depth.saturating_sub(1);
                idx += 1;
                continue;
            }
            SqlTokKind::Word => {}
            _ => {
                idx += 1;
                continue;
            }
        }

        let is_kw = |pos: usize, kw: &str| {
            tokens
                .get(pos)
                .is_some_and(|t| t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case(kw))
        };
        let word = tok.text;
        let prev_word =
            (idx > 0 && tokens[idx - 1].kind == SqlTokKind::Word).then(|| tokens[idx - 1].text);

        if word.eq_ignore_ascii_case("FROM") {
            let in_non_table_expr = non_table_from_depths.last() == Some(&paren_depth);
            let is_distinct_from = prev_word.is_some_and(|w| w.eq_ignore_ascii_case("DISTINCT"));
            if !in_non_table_expr && !is_distinct_from {
                let mut cur = idx + 1;
                loop {
                    while is_kw(cur, "ONLY") || is_kw(cur, "LATERAL") {
                        cur += 1;
                    }
                    if let Some((name, line_off, span, after)) =
                        read_tok_object_ref_span(tokens, cur)
                    {
                        let is_call = tokens
                            .get(after)
                            .is_some_and(|t| t.kind == SqlTokKind::LParen);
                        if !is_call && !ctes.contains(&name) {
                            refs.push((Kind::Data, name, base_line + line_off, span));
                        }
                        cur = after;
                        // Skip optional `[AS] alias` and check for comma-join `, table2`.
                        if is_kw(cur, "AS") {
                            cur += 1;
                        }
                        if tokens.get(cur).is_some_and(|t| {
                            matches!(t.kind, SqlTokKind::Word | SqlTokKind::Quoted)
                                && (t.kind == SqlTokKind::Quoted || !is_from_clause_ender(t.text))
                        }) {
                            cur += 1;
                        }
                        if tokens.get(cur).is_some_and(|t| t.kind == SqlTokKind::Comma) {
                            cur += 1;
                            continue;
                        }
                    }
                    break;
                }
                idx = cur;
                continue;
            }
        } else if word.eq_ignore_ascii_case("JOIN") {
            let mut cur = idx + 1;
            while is_kw(cur, "ONLY") || is_kw(cur, "LATERAL") {
                cur += 1;
            }
            if let Some((name, line_off, span, after)) = read_tok_object_ref_span(tokens, cur) {
                let is_call = tokens
                    .get(after)
                    .is_some_and(|t| t.kind == SqlTokKind::LParen);
                if !is_call && !ctes.contains(&name) {
                    refs.push((Kind::Data, name, base_line + line_off, span));
                }
                idx = after;
                continue;
            }
        } else if include_body_calls
            && (word.eq_ignore_ascii_case("PERFORM") || word.eq_ignore_ascii_case("CALL"))
            && let Some((name, line_off, span, after)) = read_tok_object_ref_span(tokens, idx + 1)
            && tokens
                .get(after)
                .is_some_and(|t| t.kind == SqlTokKind::LParen)
        {
            refs.push((Kind::Call, name, base_line + line_off, span));
            idx = after;
            continue;
        } else {
            let table_start = if (word.eq_ignore_ascii_case("INSERT")
                || word.eq_ignore_ascii_case("MERGE"))
                && is_kw(idx + 1, "INTO")
            {
                let cur = idx + 2;
                Some(cur + usize::from(is_kw(cur, "ONLY")))
            } else if word.eq_ignore_ascii_case("UPDATE")
                && !prev_word.is_some_and(|w| {
                    ["FOR", "DO", "ON", "BEFORE", "AFTER", "OF", "OR"]
                        .iter()
                        .any(|k| w.eq_ignore_ascii_case(k))
                })
            {
                let cur = idx + 1;
                Some(cur + usize::from(is_kw(cur, "ONLY")))
            } else if word.eq_ignore_ascii_case("TRUNCATE") {
                let mut cur = idx + 1;
                if is_kw(cur, "TABLE") {
                    cur += 1;
                }
                Some(cur + usize::from(is_kw(cur, "ONLY")))
            } else if (word.eq_ignore_ascii_case("ALTER") || word.eq_ignore_ascii_case("DROP"))
                && is_kw(idx + 1, "TABLE")
            {
                let mut cur = idx + 2;
                if is_kw(cur, "IF") && is_kw(cur + 1, "EXISTS") {
                    cur += 2;
                }
                Some(cur + usize::from(is_kw(cur, "ONLY")))
            } else if word.eq_ignore_ascii_case("REFERENCES") || word.eq_ignore_ascii_case("COPY") {
                Some(idx + 1)
            } else {
                None
            };
            if let Some(cur) = table_start
                && let Some((name, line_off, span, after)) = read_tok_object_ref_span(tokens, cur)
            {
                if !ctes.contains(&name) {
                    refs.push((Kind::Data, name, base_line + line_off, span));
                }
                idx = after;
                continue;
            }
        }

        idx += 1;
    }
    refs
}

fn split_sql_statements<'a>(tokens: &'a [SqlTok<'a>]) -> Vec<&'a [SqlTok<'a>]> {
    let mut statements = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate() {
        match tok.kind {
            SqlTokKind::LParen => paren_depth += 1,
            SqlTokKind::RParen => paren_depth = paren_depth.saturating_sub(1),
            SqlTokKind::Semi if paren_depth == 0 => {
                if idx > start {
                    statements.push(&tokens[start..=idx]);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < tokens.len() {
        statements.push(&tokens[start..]);
    }
    statements
}

fn sql_stmt_kw(stmt: &[SqlTok<'_>], pos: usize, kw: &str) -> bool {
    stmt.get(pos)
        .is_some_and(|t| t.kind == SqlTokKind::Word && t.text.eq_ignore_ascii_case(kw))
}

fn skip_sql_if_not_exists(stmt: &[SqlTok<'_>], mut cur: usize) -> usize {
    if sql_stmt_kw(stmt, cur, "IF")
        && sql_stmt_kw(stmt, cur + 1, "NOT")
        && sql_stmt_kw(stmt, cur + 2, "EXISTS")
    {
        cur += 3;
    }
    cur
}

fn skip_sql_if_exists(stmt: &[SqlTok<'_>], mut cur: usize) -> usize {
    if sql_stmt_kw(stmt, cur, "IF") && sql_stmt_kw(stmt, cur + 1, "EXISTS") {
        cur += 2;
    }
    cur
}

/// Recovers top-level SQL DDL definitions when `tree-sitter-sequel` hits a
/// grammar gap (e.g. `REFERENCES parent` without `(col)`, `CONSTRAINT fk
/// FOREIGN KEY` inside `CREATE TABLE`, `CREATE TRIGGER ... ON ONLY table`,
/// or `CREATE FUNCTION IF NOT EXISTS`), and repairs truncated spans.
fn recover_sql_ddl_definitions(
    source: &str,
    tokens: &[SqlTok<'_>],
    definitions: &mut Vec<Definition>,
    spans: &mut Vec<(usize, usize)>,
    recovered_decl_spans: &mut Vec<(usize, usize)>,
) {
    let mut inserted = false;
    for stmt in split_sql_statements(tokens) {
        if !sql_stmt_kw(stmt, 0, "CREATE") {
            continue;
        }
        let mut cur = 1usize;
        if sql_stmt_kw(stmt, cur, "OR") && sql_stmt_kw(stmt, cur + 1, "REPLACE") {
            cur += 2;
        }
        // Optional `DEFINER = <ident>` (MySQL/MariaDB)
        if sql_stmt_kw(stmt, cur, "DEFINER")
            && stmt.get(cur + 1).is_some_and(|t| t.text == "=")
            && stmt.get(cur + 2).is_some()
        {
            cur += 3;
        }
        while sql_stmt_kw(stmt, cur, "TEMP")
            || sql_stmt_kw(stmt, cur, "TEMPORARY")
            || sql_stmt_kw(stmt, cur, "UNLOGGED")
            || sql_stmt_kw(stmt, cur, "EXTERNAL")
            || sql_stmt_kw(stmt, cur, "RECURSIVE")
            || sql_stmt_kw(stmt, cur, "CONSTRAINT")
        {
            cur += 1;
        }
        let kind: &'static str = if sql_stmt_kw(stmt, cur, "TABLE") {
            cur = skip_sql_if_not_exists(stmt, cur + 1);
            "table"
        } else if sql_stmt_kw(stmt, cur, "MATERIALIZED") && sql_stmt_kw(stmt, cur + 1, "VIEW") {
            cur = skip_sql_if_not_exists(stmt, cur + 2);
            "view"
        } else if sql_stmt_kw(stmt, cur, "VIEW") {
            cur = skip_sql_if_not_exists(stmt, cur + 1);
            "view"
        } else if sql_stmt_kw(stmt, cur, "FUNCTION") {
            cur = skip_sql_if_not_exists(stmt, cur + 1);
            "function"
        } else if sql_stmt_kw(stmt, cur, "PROCEDURE") {
            cur = skip_sql_if_not_exists(stmt, cur + 1);
            "procedure"
        } else if sql_stmt_kw(stmt, cur, "TRIGGER") {
            cur = skip_sql_if_not_exists(stmt, cur + 1);
            "trigger"
        } else if sql_stmt_kw(stmt, cur, "TYPE") {
            cur += 1;
            let mut depth = 0usize;
            let mut is_enum = false;
            for idx in cur..stmt.len() {
                match stmt[idx].kind {
                    SqlTokKind::LParen => depth += 1,
                    SqlTokKind::RParen => depth = depth.saturating_sub(1),
                    SqlTokKind::Word if depth == 0 && stmt[idx].text.eq_ignore_ascii_case("AS") => {
                        if sql_stmt_kw(stmt, idx + 1, "ENUM") {
                            is_enum = true;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if is_enum { "enum" } else { "type" }
        } else if sql_stmt_kw(stmt, cur, "SCHEMA") {
            cur = skip_sql_if_not_exists(stmt, cur + 1);
            if sql_stmt_kw(stmt, cur, "AUTHORIZATION") {
                cur += 1;
            }
            "schema"
        } else {
            continue;
        };
        let Some((name, decl_line_off, name_range, _)) = read_tok_object_ref_span(stmt, cur) else {
            continue;
        };
        let stmt_start = stmt[0].start;
        let stmt_end = stmt[stmt.len() - 1].end;
        let start_line = stmt[0].line_offset + 1;
        let end_line = line_at_offset(source, stmt_end.saturating_sub(1));
        let decl_line = decl_line_off + 1;

        if let Some(idx) = spans
            .iter()
            .position(|&(s, e)| (s <= name_range.start && name_range.end <= e) || s == stmt_start)
        {
            if spans[idx].1 < stmt_end {
                definitions[idx].bytes.end = stmt_end;
                definitions[idx].end = definitions[idx].end.max(end_line);
                spans[idx].1 = stmt_end;
            }
            continue;
        }
        let header_end = source[stmt_start..stmt_end]
            .find('\n')
            .map_or(stmt_end, |rel| stmt_start + rel);
        recovered_decl_spans.push((name_range.start, name_range.end));
        definitions.push(Definition {
            bytes: stmt_start..stmt_end,
            signature_start: stmt_start,
            header_end,
            name: name.clone(),
            path: name,
            kind: kind.to_owned(),
            start: start_line,
            end: end_line,
            declaration: decl_line,
            test: false,
        });
        spans.push((stmt_start, stmt_end));
        inserted = true;
    }
    if inserted {
        let mut order: Vec<usize> = (0..definitions.len()).collect();
        order.sort_by_key(|&i| (spans[i].0, std::cmp::Reverse(spans[i].1)));
        let old_defs = std::mem::take(definitions);
        let old_spans = std::mem::take(spans);
        let mut slots: Vec<Option<Definition>> = old_defs.into_iter().map(Some).collect();
        for i in order {
            definitions.push(slots[i].take().unwrap());
            spans.push(old_spans[i]);
        }
    }
}

/// Extracts SQL foreign-key `REFERENCES`, and (when `has_error`) recovers
/// `ALTER TABLE`, `DROP TABLE`, `CREATE INDEX`, `CREATE TRIGGER` (`ON` /
/// `EXECUTE FUNCTION|PROCEDURE`), `CREATE VIEW` (`FROM`/`JOIN`), and `ALTER
/// TYPE` references that `tree-sitter-sequel` could not parse cleanly.
fn extract_sql_supplemental_refs<'a>(
    tokens: &[SqlTok<'a>],
    has_error: bool,
    def_spans: &[(usize, usize)],
    references: &mut Vec<Reference>,
    seen: &mut HashSet<ReferenceKey<'a>>,
) {
    let mut push_ref = |kind: Kind, name: String, line: usize, span: std::ops::Range<usize>| {
        let from = parent_symbol(def_spans, span);
        let key = (kind as u8, line, from, Cow::Owned(name), None, None);
        if !seen.contains(&key) {
            let owned = key.3.as_ref().to_owned();
            seen.insert(key);
            references.push(Reference {
                qualifier: None,
                target: None,
                name: owned,
                from,
                line,
                kind,
            });
        }
    };

    for stmt in split_sql_statements(tokens) {
        if stmt.is_empty() || sql_stmt_kw(stmt, 0, "GRANT") || sql_stmt_kw(stmt, 0, "REVOKE") {
            continue;
        }
        // Foreign keys (`REFERENCES [schema.]<table>`) inside CREATE TABLE / ALTER TABLE,
        // including PostgreSQL shorthand without `(col)` and `CONSTRAINT fk FOREIGN KEY`.
        for idx in 0..stmt.len() {
            if sql_stmt_kw(stmt, idx, "REFERENCES")
                && !sql_stmt_kw(stmt, idx + 1, "ON")
                && let Some((name, line_off, span, _)) = read_tok_object_ref_span(stmt, idx + 1)
            {
                push_ref(Kind::Data, name, line_off + 1, span);
            }
        }
        if !has_error {
            continue;
        }
        if (sql_stmt_kw(stmt, 0, "ALTER") || sql_stmt_kw(stmt, 0, "DROP"))
            && sql_stmt_kw(stmt, 1, "TABLE")
        {
            let mut cur = skip_sql_if_exists(stmt, 2);
            if sql_stmt_kw(stmt, cur, "ONLY") {
                cur += 1;
            }
            if let Some((name, line_off, span, _)) = read_tok_object_ref_span(stmt, cur) {
                push_ref(Kind::Data, name, line_off + 1, span);
            }
            continue;
        }
        if sql_stmt_kw(stmt, 0, "ALTER") && sql_stmt_kw(stmt, 1, "TYPE") {
            let cur = skip_sql_if_exists(stmt, 2);
            if let Some((name, line_off, span, _)) = read_tok_object_ref_span(stmt, cur) {
                push_ref(Kind::Reference, name, line_off + 1, span);
            }
            continue;
        }
        if !sql_stmt_kw(stmt, 0, "CREATE") {
            continue;
        }
        let mut cur = 1usize;
        if sql_stmt_kw(stmt, cur, "OR") && sql_stmt_kw(stmt, cur + 1, "REPLACE") {
            cur += 2;
        }
        if sql_stmt_kw(stmt, cur, "DEFINER")
            && stmt.get(cur + 1).is_some_and(|t| t.text == "=")
            && stmt.get(cur + 2).is_some()
        {
            cur += 3;
        }
        while sql_stmt_kw(stmt, cur, "UNIQUE")
            || sql_stmt_kw(stmt, cur, "TEMP")
            || sql_stmt_kw(stmt, cur, "TEMPORARY")
            || sql_stmt_kw(stmt, cur, "UNLOGGED")
            || sql_stmt_kw(stmt, cur, "EXTERNAL")
            || sql_stmt_kw(stmt, cur, "RECURSIVE")
            || sql_stmt_kw(stmt, cur, "CONSTRAINT")
        {
            cur += 1;
        }
        if sql_stmt_kw(stmt, cur, "INDEX") {
            let mut depth = 0usize;
            for idx in (cur + 1)..stmt.len() {
                match stmt[idx].kind {
                    SqlTokKind::LParen => depth += 1,
                    SqlTokKind::RParen => depth = depth.saturating_sub(1),
                    SqlTokKind::Word if depth == 0 && stmt[idx].text.eq_ignore_ascii_case("ON") => {
                        let mut target = idx + 1;
                        if sql_stmt_kw(stmt, target, "ONLY") {
                            target += 1;
                        }
                        if let Some((name, line_off, span, _)) =
                            read_tok_object_ref_span(stmt, target)
                        {
                            push_ref(Kind::Data, name, line_off + 1, span);
                        }
                        break;
                    }
                    _ => {}
                }
            }
        } else if sql_stmt_kw(stmt, cur, "TRIGGER") {
            let mut depth = 0usize;
            let mut idx = cur + 1;
            while idx < stmt.len() {
                match stmt[idx].kind {
                    SqlTokKind::LParen => depth += 1,
                    SqlTokKind::RParen => depth = depth.saturating_sub(1),
                    SqlTokKind::Word if depth == 0 => {
                        if stmt[idx].text.eq_ignore_ascii_case("ON") {
                            let mut target = idx + 1;
                            if sql_stmt_kw(stmt, target, "ONLY") {
                                target += 1;
                            }
                            if let Some((name, line_off, span, after)) =
                                read_tok_object_ref_span(stmt, target)
                            {
                                push_ref(Kind::Data, name, line_off + 1, span);
                                idx = after;
                                continue;
                            }
                        } else if stmt[idx].text.eq_ignore_ascii_case("EXECUTE")
                            && (sql_stmt_kw(stmt, idx + 1, "FUNCTION")
                                || sql_stmt_kw(stmt, idx + 1, "PROCEDURE"))
                            && let Some((name, line_off, span, after)) =
                                read_tok_object_ref_span(stmt, idx + 2)
                        {
                            push_ref(Kind::Call, name, line_off + 1, span);
                            idx = after;
                            continue;
                        }
                    }
                    _ => {}
                }
                idx += 1;
            }
        } else if (sql_stmt_kw(stmt, cur, "VIEW")
            || (sql_stmt_kw(stmt, cur, "MATERIALIZED") && sql_stmt_kw(stmt, cur + 1, "VIEW")))
            && let Some(as_idx) = {
                let mut depth = 0usize;
                let mut found = None;
                for (i, tok) in stmt.iter().enumerate().skip(cur + 1) {
                    match tok.kind {
                        SqlTokKind::LParen => depth += 1,
                        SqlTokKind::RParen => depth = depth.saturating_sub(1),
                        SqlTokKind::Word if depth == 0 && tok.text.eq_ignore_ascii_case("AS") => {
                            found = Some(i);
                            break;
                        }
                        _ => {}
                    }
                }
                found
            }
        {
            for (kind, name, line, span) in
                extract_sql_query_refs_from_tokens(&stmt[as_idx + 1..], 1, false)
            {
                push_ref(kind, name, line, span);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Helm chart `values.yaml` & Go-template extraction (zero regex, UTF-8 safe)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HelmRole {
    Values,
    Template,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HelmFacts {
    pub chart_root: String,
    pub lines: usize,
    pub definitions: Vec<Definition>,
    pub references: Vec<Reference>,
}

fn normalized_rel_path(file: &str) -> Cow<'_, str> {
    if file.contains('\\') {
        Cow::Owned(file.replace('\\', "/"))
    } else {
        Cow::Borrowed(file)
    }
}

/// Identifies every Helm chart root directory in `files` by locating `Chart.yaml`
/// (or `Chart.yml`) manifests outside `templates/` directories.
pub fn helm_chart_roots(files: &BTreeSet<String>) -> BTreeSet<String> {
    let mut roots = BTreeSet::new();
    for file in files {
        let norm = normalized_rel_path(file);
        let (dir, name) = norm.rsplit_once('/').unwrap_or(("", norm.as_ref()));
        if (name == "Chart.yaml" || name == "Chart.yml")
            && !dir.split('/').any(|seg| seg == "templates")
        {
            roots.insert(dir.to_owned());
        }
    }
    roots
}

fn is_helm_values_file(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if !ext.eq_ignore_ascii_case("yaml") && !ext.eq_ignore_ascii_case("yml") {
        return false;
    }
    stem.eq_ignore_ascii_case("values")
        || stem.get(..7).is_some_and(|prefix| {
            prefix.eq_ignore_ascii_case("values.") || prefix.eq_ignore_ascii_case("values-")
        })
}

fn is_helm_template_file(rel: &str) -> bool {
    let Some(under_templates) = rel.strip_prefix("templates/") else {
        return false;
    };
    let name = under_templates
        .rsplit_once('/')
        .map_or(under_templates, |(_, file)| file);
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ext.eq_ignore_ascii_case("yaml")
        || ext.eq_ignore_ascii_case("yml")
        || ext.eq_ignore_ascii_case("tpl")
}

/// Classifies `file` when it belongs to one of `chart_roots`: either a chart
/// `values*.yaml` file alongside `Chart.yaml`, or a template under `templates/`.
/// Plain non-Helm YAML files return `None`.
pub fn helm_file_role(file: &str, chart_roots: &BTreeSet<String>) -> Option<(String, HelmRole)> {
    if chart_roots.is_empty() {
        return None;
    }
    let norm = normalized_rel_path(file);
    let mut best: Option<(&str, &str)> = None;
    for root in chart_roots {
        let rel = if root.is_empty() {
            Some(norm.as_ref())
        } else {
            norm.strip_prefix(root.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
        };
        if let Some(rel) = rel
            && best.is_none_or(|(prev_root, _)| root.len() >= prev_root.len())
        {
            best = Some((root.as_str(), rel));
        }
    }
    let (chart_root, rel) = best?;
    if !rel.contains('/') && is_helm_values_file(rel) {
        Some((chart_root.to_owned(), HelmRole::Values))
    } else if is_helm_template_file(rel) {
        Some((chart_root.to_owned(), HelmRole::Template))
    } else {
        None
    }
}

pub fn parse_helm(chart_root: String, role: HelmRole, source: &str) -> HelmFacts {
    match role {
        HelmRole::Values => parse_helm_values(chart_root, source),
        HelmRole::Template => parse_helm_template(chart_root, source),
    }
}

fn parse_yaml_mapping_key(rest: &str) -> Option<(&str, &str)> {
    let first = rest.chars().next()?;
    if first == '"' {
        let mut escaped = false;
        for (idx, ch) in rest.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                let key = &rest[1..idx];
                let after_quote = rest[idx + 1..].trim_start_matches([' ', '\t']);
                let after_colon = after_quote.strip_prefix(':')?;
                if after_colon.is_empty() || after_colon.starts_with([' ', '\t']) {
                    return (!key.is_empty()).then_some((key, after_colon));
                }
                return None;
            }
        }
        return None;
    }
    if first == '\'' {
        let mut iter = rest.char_indices().skip(1).peekable();
        while let Some((idx, ch)) = iter.next() {
            if ch == '\'' {
                if iter.peek().is_some_and(|&(_, next)| next == '\'') {
                    iter.next();
                    continue;
                }
                let key = &rest[1..idx];
                let after_quote = rest[idx + 1..].trim_start_matches([' ', '\t']);
                let after_colon = after_quote.strip_prefix(':')?;
                if after_colon.is_empty() || after_colon.starts_with([' ', '\t']) {
                    return (!key.is_empty()).then_some((key, after_colon));
                }
                return None;
            }
        }
        return None;
    }
    if matches!(
        first,
        '#' | '-' | '{' | '}' | '[' | ']' | '&' | '*' | '!' | '?' | '%' | '@' | '`'
    ) || rest.starts_with("{{")
    {
        return None;
    }
    for (idx, ch) in rest.char_indices() {
        if ch == ':' {
            let after_colon = &rest[idx + 1..];
            if after_colon.is_empty() || after_colon.starts_with([' ', '\t']) {
                let key = rest[..idx].trim_end_matches([' ', '\t']);
                if key.is_empty()
                    || key.contains(['{', '}', '[', ']', ',', '#'])
                    || key.contains("{{")
                {
                    return None;
                }
                return Some((key, after_colon));
            }
        }
    }
    None
}

fn is_yaml_block_scalar(after_colon: &str) -> bool {
    let val = after_colon.trim_start_matches([' ', '\t']);
    let Some(rest) = val.strip_prefix('|').or_else(|| val.strip_prefix('>')) else {
        return false;
    };
    let header = rest.split([' ', '\t', '#']).next().unwrap_or("");
    header.chars().all(|ch| matches!(ch, '-' | '+' | '1'..='9'))
}

fn is_yaml_empty_or_comment(after_colon: &str) -> bool {
    let val = after_colon.trim_start_matches([' ', '\t']);
    val.is_empty() || val.starts_with('#')
}

fn parse_helm_values(chart_root: String, source: &str) -> HelmFacts {
    let lines = source.lines().count().max(1);
    let mut definitions: Vec<Definition> = Vec::new();
    let mut active_l0: Option<(usize, String, bool)> = None;
    let mut active_l1: Option<(usize, usize)> = None;
    let mut section_child_indent: Option<usize> = None;
    let mut block_scalar_indent: Option<usize> = None;
    let mut sequence_indent: Option<usize> = None;

    let mut byte_offset = 0usize;
    for (idx, raw_line) in source.split_inclusive('\n').enumerate() {
        let line_no = idx + 1;
        let line_start = byte_offset;
        byte_offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let line_end = line_start + line.len();
        let rest = line.trim_start_matches([' ', '\t']);
        if rest.is_empty() {
            continue;
        }
        let indent = line.len() - rest.len();

        if let Some(parent_indent) = block_scalar_indent {
            if indent > parent_indent {
                if let Some((l0_idx, _, _)) = active_l0 {
                    definitions[l0_idx].end = line_no;
                    definitions[l0_idx].bytes.end = line_end;
                }
                if let Some((l1_idx, l1_indent)) = active_l1
                    && parent_indent >= l1_indent
                {
                    definitions[l1_idx].end = line_no;
                    definitions[l1_idx].bytes.end = line_end;
                }
                continue;
            }
            block_scalar_indent = None;
        }

        if rest.starts_with('#') {
            continue;
        }
        if rest == "---" || rest == "..." || rest.starts_with("--- ") || rest.starts_with("... ") {
            active_l0 = None;
            active_l1 = None;
            section_child_indent = None;
            sequence_indent = None;
            continue;
        }

        let is_seq_item = rest == "-" || rest.starts_with("- ") || rest.starts_with("-\t");
        if let Some(seq_indent) = sequence_indent {
            if indent > seq_indent || (indent == seq_indent && is_seq_item) {
                if let Some((l0_idx, _, _)) = active_l0 {
                    definitions[l0_idx].end = line_no;
                    definitions[l0_idx].bytes.end = line_end;
                }
                if let Some((l1_idx, l1_indent)) = active_l1
                    && seq_indent >= l1_indent
                {
                    definitions[l1_idx].end = line_no;
                    definitions[l1_idx].bytes.end = line_end;
                }
                continue;
            }
            sequence_indent = None;
        }
        if is_seq_item {
            if indent > 0 {
                if let Some((l0_idx, _, _)) = active_l0 {
                    definitions[l0_idx].end = line_no;
                    definitions[l0_idx].bytes.end = line_end;
                }
                if let Some((l1_idx, l1_indent)) = active_l1
                    && indent >= l1_indent
                {
                    definitions[l1_idx].end = line_no;
                    definitions[l1_idx].bytes.end = line_end;
                }
                sequence_indent = Some(indent);
            } else if let Some((l0_idx, _, true)) = active_l0
                && section_child_indent.is_none()
            {
                definitions[l0_idx].end = line_no;
                definitions[l0_idx].bytes.end = line_end;
                sequence_indent = Some(0);
            } else {
                active_l0 = None;
                active_l1 = None;
                section_child_indent = None;
            }
            continue;
        }

        if indent == 0 {
            active_l0 = None;
            active_l1 = None;
            section_child_indent = None;
            if let Some((key, after_colon)) = parse_yaml_mapping_key(rest) {
                let full = format!("values.{key}");
                let def_idx = definitions.len();
                definitions.push(Definition {
                    bytes: line_start..line_end,
                    signature_start: line_start,
                    header_end: line_end,
                    name: full.clone(),
                    path: full,
                    kind: "value".to_owned(),
                    start: line_no,
                    end: line_no,
                    declaration: line_no,
                    test: false,
                });
                let accepts_children = is_yaml_empty_or_comment(after_colon);
                active_l0 = Some((def_idx, key.to_owned(), accepts_children));
                if is_yaml_block_scalar(after_colon) {
                    block_scalar_indent = Some(0);
                }
            }
            continue;
        }

        if let Some((l0_idx, ref l0_key, accepts_children)) = active_l0 {
            definitions[l0_idx].end = line_no;
            definitions[l0_idx].bytes.end = line_end;
            if !accepts_children {
                continue;
            }
            if section_child_indent.is_none_or(|c| indent == c) {
                if let Some((key, after_colon)) = parse_yaml_mapping_key(rest) {
                    if section_child_indent.is_none() {
                        section_child_indent = Some(indent);
                    }
                    let full = format!("values.{l0_key}.{key}");
                    let def_idx = definitions.len();
                    definitions.push(Definition {
                        bytes: line_start..line_end,
                        signature_start: line_start,
                        header_end: line_end,
                        name: full.clone(),
                        path: full,
                        kind: "value".to_owned(),
                        start: line_no,
                        end: line_no,
                        declaration: line_no,
                        test: false,
                    });
                    active_l1 = Some((def_idx, indent));
                    if is_yaml_block_scalar(after_colon) {
                        block_scalar_indent = Some(indent);
                    }
                } else if section_child_indent.is_some()
                    && let Some((l1_idx, _)) = active_l1
                {
                    definitions[l1_idx].end = line_no;
                    definitions[l1_idx].bytes.end = line_end;
                }
            } else if section_child_indent.is_some_and(|c| indent > c) {
                if let Some((l1_idx, _)) = active_l1 {
                    definitions[l1_idx].end = line_no;
                    definitions[l1_idx].bytes.end = line_end;
                }
                if let Some((_, after_colon)) = parse_yaml_mapping_key(rest)
                    && is_yaml_block_scalar(after_colon)
                {
                    block_scalar_indent = Some(indent);
                }
            }
        }
    }

    HelmFacts {
        chart_root,
        lines,
        definitions,
        references: Vec::new(),
    }
}

enum HelmToken<'a> {
    Word(&'a str, usize),
    Str(String, usize),
    Punct,
}

fn tokenize_helm_action(body: &str, start_line: usize) -> Vec<HelmToken<'_>> {
    let mut tokens = Vec::new();
    let mut line = start_line;
    let mut chars = body.char_indices().peekable();
    while let Some(&(idx, ch)) = chars.peek() {
        if ch.is_whitespace() {
            if ch == '\n' {
                line += 1;
            }
            chars.next();
            continue;
        }
        if ch == '/' && body[idx..].starts_with("/*") {
            chars.next();
            chars.next();
            while let Some((c_idx, c)) = chars.next() {
                if c == '\n' {
                    line += 1;
                }
                if c == '*' && body[c_idx + 1..].starts_with('/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        if ch == '"' {
            let tok_line = line;
            chars.next();
            let mut decoded = String::new();
            let mut escaped = false;
            for (_, c) in chars.by_ref() {
                if c == '\n' {
                    line += 1;
                }
                if escaped {
                    match c {
                        'n' => decoded.push('\n'),
                        'r' => decoded.push('\r'),
                        't' => decoded.push('\t'),
                        other => decoded.push(other),
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    break;
                } else {
                    decoded.push(c);
                }
            }
            tokens.push(HelmToken::Str(decoded, tok_line));
            continue;
        }
        if ch == '`' {
            let tok_line = line;
            chars.next();
            let content_start = idx + 1;
            let mut content_end = body.len();
            for (c_idx, c) in chars.by_ref() {
                if c == '\n' {
                    line += 1;
                }
                if c == '`' {
                    content_end = c_idx;
                    break;
                }
            }
            tokens.push(HelmToken::Str(
                body[content_start..content_end].to_owned(),
                tok_line,
            ));
            continue;
        }
        if matches!(ch, '(' | ')' | '|' | ',' | ';' | ':' | '=') {
            chars.next();
            tokens.push(HelmToken::Punct);
            continue;
        }
        let tok_line = line;
        let word_start = idx;
        let mut word_end = body.len();
        while let Some(&(c_idx, c)) = chars.peek() {
            if c.is_whitespace()
                || matches!(c, '(' | ')' | '|' | ',' | ';' | ':' | '=' | '"' | '`')
                || (c == '/' && body[c_idx..].starts_with("/*"))
            {
                word_end = c_idx;
                break;
            }
            chars.next();
        }
        if word_end > word_start {
            tokens.push(HelmToken::Word(&body[word_start..word_end], tok_line));
        }
    }
    tokens
}

fn helm_values_ref_target(word: &str) -> Option<String> {
    let rest = word
        .strip_prefix(".Values.")
        .or_else(|| word.strip_prefix("$.Values."))?;
    let mut end = rest.len();
    for (idx, ch) in rest.char_indices() {
        if !(ch == '.' || ch == '_' || ch.is_alphanumeric()) {
            end = idx;
            break;
        }
    }
    let clean = rest[..end].trim_end_matches('.');
    if clean.is_empty() || clean.split('.').any(str::is_empty) {
        return None;
    }
    Some(format!("values.{clean}"))
}

fn strip_helm_action_trim(mut body: &str) -> &str {
    if body.starts_with('-') && body[1..].starts_with(|ch: char| ch.is_whitespace() || ch == '/') {
        body = &body[1..];
    }
    if body.ends_with('-')
        && (body.len() == 1
            || body[..body.len() - 1].ends_with(|ch: char| ch.is_whitespace() || ch == '/'))
    {
        body = &body[..body.len() - 1];
    }
    body
}

fn parse_helm_template(chart_root: String, source: &str) -> HelmFacts {
    let lines = source.lines().count().max(1);
    let mut definitions: Vec<Definition> = Vec::new();
    let mut references: Vec<Reference> = Vec::new();
    let mut seen: HashSet<(u8, usize, Option<usize>, String)> = HashSet::new();
    let mut define_stack: Vec<(usize, usize)> = Vec::new();

    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;

    while i < bytes.len() {
        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'{' && bytes.get(i + 1) == Some(&b'{') {
            let action_start_byte = i;
            let action_start_line = line;
            let inner_start = i + 2;
            let mut j = inner_start;
            let mut end_line = line;
            let mut in_quote = false;
            let mut in_raw = false;
            let mut in_comment = false;
            let mut closed_at = None;

            while j < bytes.len() {
                let b = bytes[j];
                if b == b'\n' {
                    end_line += 1;
                }
                if in_comment {
                    if b == b'*' && bytes.get(j + 1) == Some(&b'/') {
                        in_comment = false;
                        j += 2;
                        continue;
                    }
                    j += 1;
                    continue;
                }
                if in_raw {
                    if b == b'`' {
                        in_raw = false;
                    }
                    j += 1;
                    continue;
                }
                if in_quote {
                    if b == b'\\' {
                        j += 1;
                        if j < bytes.len() {
                            if bytes[j] == b'\n' {
                                end_line += 1;
                            }
                            j += source[j..].chars().next().map_or(1, char::len_utf8);
                        }
                        continue;
                    }
                    if b == b'"' {
                        in_quote = false;
                    }
                    j += 1;
                    continue;
                }
                if b == b'/' && bytes.get(j + 1) == Some(&b'*') {
                    in_comment = true;
                    j += 2;
                    continue;
                }
                if b == b'"' {
                    in_quote = true;
                    j += 1;
                    continue;
                }
                if b == b'`' {
                    in_raw = true;
                    j += 1;
                    continue;
                }
                if b == b'}' && bytes.get(j + 1) == Some(&b'}') {
                    closed_at = Some(j);
                    break;
                }
                j += 1;
            }

            let Some(inner_end) = closed_at else {
                break;
            };
            let action_end_byte = inner_end + 2;
            let action_end_line = end_line;

            let body = strip_helm_action_trim(&source[inner_start..inner_end]);

            let tokens = tokenize_helm_action(body, action_start_line);
            if !tokens.is_empty() {
                match tokens.first() {
                    Some(HelmToken::Word("define", def_line)) => {
                        if let Some(HelmToken::Str(name, _)) = tokens.get(1)
                            && !name.is_empty()
                        {
                            let def_idx = definitions.len();
                            definitions.push(Definition {
                                bytes: action_start_byte..action_end_byte,
                                signature_start: action_start_byte,
                                header_end: action_end_byte,
                                name: name.clone(),
                                path: name.clone(),
                                kind: "template".to_owned(),
                                start: action_start_line,
                                end: action_end_line,
                                declaration: *def_line,
                                test: false,
                            });
                            define_stack.push((def_idx, 1));
                        }
                    }
                    Some(HelmToken::Word("if" | "range" | "with" | "block", _)) => {
                        if let Some((_, depth)) = define_stack.last_mut() {
                            *depth += 1;
                        }
                    }
                    Some(HelmToken::Word("end", _)) => {
                        if let Some((def_idx, depth)) = define_stack.last_mut() {
                            *depth -= 1;
                            if *depth == 0 {
                                let idx = *def_idx;
                                definitions[idx].end = action_end_line;
                                definitions[idx].bytes.end = action_end_byte;
                                define_stack.pop();
                            }
                        }
                    }
                    _ => {}
                }

                let from = define_stack.last().map(|&(def_idx, _)| def_idx);
                let mut push_ref = |name: String, ref_line: usize, kind: Kind| {
                    if seen.insert((kind as u8, ref_line, from, name.clone())) {
                        references.push(Reference {
                            qualifier: None,
                            target: None,
                            name,
                            from,
                            line: ref_line,
                            kind,
                        });
                    }
                };

                for (tok_idx, tok) in tokens.iter().enumerate() {
                    let HelmToken::Word(word, tok_line) = tok else {
                        continue;
                    };
                    if (*word == "include" || *word == "template")
                        && let Some(HelmToken::Str(target, str_line)) = tokens.get(tok_idx + 1)
                        && !target.is_empty()
                    {
                        push_ref(target.clone(), *str_line, Kind::Call);
                        continue;
                    }
                    if *word == "index"
                        && let Some(HelmToken::Word(".Values" | "$.Values", _)) =
                            tokens.get(tok_idx + 1)
                        && let Some(HelmToken::Str(k1, str_line)) = tokens.get(tok_idx + 2)
                        && !k1.is_empty()
                    {
                        let target = match tokens.get(tok_idx + 3) {
                            Some(HelmToken::Str(k2, _)) if !k2.is_empty() => {
                                format!("values.{k1}.{k2}")
                            }
                            _ => format!("values.{k1}"),
                        };
                        push_ref(target, *str_line, Kind::Reference);
                        continue;
                    }
                    if let Some(target) = helm_values_ref_target(word) {
                        push_ref(target, *tok_line, Kind::Reference);
                    }
                }
            }

            line = action_end_line;
            i = action_end_byte;
            continue;
        }
        i += 1;
    }

    for (def_idx, _) in define_stack {
        definitions[def_idx].end = lines;
        definitions[def_idx].bytes.end = source.len();
    }

    HelmFacts {
        chart_root,
        lines,
        definitions,
        references,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "lang-core")]
    #[test]
    fn owners_of_many_top_level_definitions_are_found_in_linear_time() {
        // Each definition used to look for its owner through every earlier
        // definition, so a generated file of thousands of top-level functions
        // took tens of seconds to index.
        let mut source =
            String::from("class Head {\n  run() { return 1; }\n  stop() { return 2; }\n}\n");
        for i in 0..16_000 {
            source.push_str(&format!("export function f{i}(a) {{ return a + {i}; }}\n"));
        }
        source.push_str("class Tail {\n  last() { return 3; }\n}\n");
        let started = std::time::Instant::now();
        let facts = Parsers::default()
            .parse(Grammar::JavaScript, &source)
            .unwrap();
        let elapsed = started.elapsed();
        let paths: Vec<&str> = facts
            .definitions
            .iter()
            .map(|definition| definition.path.as_str())
            .collect();
        for path in [
            "Head::run",
            "Head::stop",
            "f0",
            "f15999",
            "Tail",
            "Tail::last",
        ] {
            assert!(
                paths.contains(&path),
                "{path} missing from {:?}",
                &paths[..8]
            );
        }
        assert!(
            elapsed < std::time::Duration::from_secs(8),
            "parsing took {elapsed:?}"
        );
    }

    #[test]
    fn grammars_come_from_names_shebangs_and_objective_c_markers() {
        for (file, text, grammar) in [
            (
                "bin/deploy",
                "#!/usr/bin/env python3.12\n",
                Some(Grammar::Python),
            ),
            ("bin/run", "#!/bin/zsh -e\n", Some(Grammar::Bash)),
            (
                "bin/serve",
                "#!/usr/bin/env -S node --no-warnings\n",
                Some(Grammar::JavaScript),
            ),
            (
                "bin/task",
                "#!/usr/bin/env -S deno run\n",
                Some(Grammar::TypeScript),
            ),
            ("bin/report", "#!/usr/bin/ruby\n", Some(Grammar::Ruby)),
            (
                "bin/setup",
                "#!/usr/bin/env pwsh\n",
                Some(Grammar::PowerShell),
            ),
            ("bin/legacy", "#!/usr/bin/perl\n", None),
            ("bin/notes", "plain text\n", None),
            ("Jenkinsfile", "pipeline {}\n", Some(Grammar::Groovy)),
            // An extension wins over a shebang.
            ("tool.py", "#!/bin/sh\n", Some(Grammar::Python)),
            (
                "Thing.h",
                "#import <Foundation/Foundation.h>\n",
                Some(Grammar::ObjectiveC),
            ),
            ("thing.h", "int thing(void);\n", Some(Grammar::C)),
            (
                "Thing.m",
                "@implementation Thing\n@end\n",
                Some(Grammar::ObjectiveC),
            ),
            ("total.m", "function y = total(x)\n  y = x;\nend\n", None),
            ("build.gradle", "", Some(Grammar::Groovy)),
            ("App.vue", "", Some(Grammar::Vue)),
        ] {
            assert_eq!(
                Grammar::detect(file, text),
                grammar.filter(|g| g.is_available()),
                "{file}"
            );
        }
    }

    #[test]
    fn bare_macro_lines_are_blanked_in_place() {
        let source =
            "NS_ASSUME_NONNULL_BEGIN\r\nNS_HEADER_AUDIT_BEGIN(nullability)\nFOO_BAR(x);\n@end\n";
        let blanked = blank_bare_macros(source);
        assert_eq!(blanked.len(), source.len());
        assert_eq!(
            blanked.split_whitespace().collect::<Vec<_>>(),
            ["FOO_BAR(x);", "@end"]
        );
    }

    #[cfg(all(feature = "lang-core", feature = "lang-jvm"))]
    #[test]
    fn outline_headers_trim_go_struct_bodies_and_long_polyglot_initializers() {
        let mut parsers = Parsers::default();

        let go_src = concat!(
            "package server\n\n",
            "type Server struct {\n",
            "    addr string\n",
            "    port int\n",
            "}\n\n",
            "type Handler interface {\n",
            "    Serve(req string) error\n",
            "}\n",
        );
        let go_facts = parsers.parse(Grammar::Go, go_src).unwrap();
        let sig = |facts: &Facts, src: &str, name: &str| {
            let def = facts.definitions.iter().find(|d| d.name == name).unwrap();
            src[def.signature_start..def.header_end]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert_eq!(sig(&go_facts, go_src, "Server"), "Server struct");
        assert_eq!(sig(&go_facts, go_src, "Handler"), "Handler interface");

        let ts_src = concat!(
            "export type UserId = string;\n",
            "export type ComplexConfig = {\n",
            "  endpoint: string;\n",
            "  retries: number;\n",
            "  timeoutMs: number;\n",
            "};\n",
            "export const handle = (id: UserId): Promise<void> => {\n",
            "  return Promise.resolve();\n",
            "};\n",
        );
        let ts_facts = parsers.parse(Grammar::TypeScript, ts_src).unwrap();
        assert_eq!(
            sig(&ts_facts, ts_src, "UserId"),
            "export type UserId = string;"
        );
        assert_eq!(
            sig(&ts_facts, ts_src, "ComplexConfig"),
            "export type ComplexConfig"
        );
        assert_eq!(
            sig(&ts_facts, ts_src, "handle"),
            "export const handle = (id: UserId): Promise<void> =>"
        );

        let kt_src = concat!(
            "val LIMIT = 42\n",
            "val DEFAULT_RULES: List<String> = listOf(\n",
            "    \"rule-one\",\n",
            "    \"rule-two\",\n",
            ")\n",
        );
        let kt_facts = parsers.parse(Grammar::Kotlin, kt_src).unwrap();
        assert_eq!(sig(&kt_facts, kt_src, "LIMIT"), "val LIMIT = 42");
        assert_eq!(
            sig(&kt_facts, kt_src, "DEFAULT_RULES"),
            "val DEFAULT_RULES: List<String>"
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn js_ts_tsx_test_blocks_extract_suites_tests_modifiers_and_each() {
        let mut parsers = Parsers::default();
        let ts_src = concat!(
            "import { describe, it, test, expect, beforeEach } from 'vitest';\n\n",
            "describe('OrderService', () => {\n",
            "  beforeEach(() => {});\n",
            "  it('creates an order', async () => {\n",
            "    expect(1).toBe(1);\n",
            "  });\n",
            "  it.skip('handles timeout', () => {\n",
            "    expect(true).toBe(true);\n",
            "  });\n",
            "  test.only(`retries ${3} times`, () => {\n",
            "    expect(3).toBe(3);\n",
            "  });\n",
            "  test.each([1, 2, 3])('handles %i', (n) => {\n",
            "    expect(n).toBeGreaterThan(0);\n",
            "  });\n",
            "  it.each`\n",
            "    a | b\n",
            "    ${1} | ${2}\n",
            "  `('adds $a and $b', ({ a, b }) => {\n",
            "    expect(a + b).toBeGreaterThan(0);\n",
            "  });\n",
            "});\n\n",
            "test.describe.only('Playwright suite', () => {\n",
            "  test('renders page', async () => {\n",
            "    expect(1).toBe(1);\n",
            "  });\n",
            "});\n",
        );
        for grammar in [Grammar::JavaScript, Grammar::TypeScript, Grammar::Tsx] {
            let facts = parsers.parse(grammar, ts_src).unwrap();
            let tests: Vec<_> = facts
                .definitions
                .iter()
                .filter(|d| d.kind == "test")
                .map(|d| (d.path.as_str(), d.test))
                .collect();
            assert_eq!(
                tests,
                [
                    ("\"OrderService\"", true),
                    ("\"OrderService\"::\"creates an order\"", true),
                    ("\"OrderService\"::\"handles timeout\"", true),
                    ("\"OrderService\"::\"retries ${3} times\"", true),
                    ("\"OrderService\"::\"handles %i\"", true),
                    ("\"OrderService\"::\"adds $a and $b\"", true),
                    ("\"Playwright suite\"", true),
                    ("\"Playwright suite\"::\"renders page\"", true),
                ],
                "{grammar:?}"
            );
            for def in facts.definitions.iter().filter(|d| d.kind == "test") {
                let slice = &ts_src[def.bytes.clone()];
                assert!(
                    slice.ends_with(')'),
                    "expected exact call_expression bytes for {}: {slice:?}",
                    def.path
                );
            }
        }
    }

    #[cfg(feature = "lang-web")]
    #[test]
    fn ruby_rspec_blocks_extract_describe_context_it_specify() {
        let mut parsers = Parsers::default();
        let src = concat!(
            "require 'spec_helper'\n\n",
            "RSpec.describe MyApp::OrderService do\n",
            "  describe '#total' do\n",
            "    context 'when discounted' do\n",
            "      it 'applies discount' do\n",
            "        expect(1).to eq(1)\n",
            "      end\n\n",
            "      specify('handles zero') { expect(0).to eq(0) }\n",
            "    end\n",
            "  end\n",
            "end\n\n",
            "other.describe('not rspec') do\n",
            "  puts 'ignored'\n",
            "end\n",
        );
        let facts = parsers.parse(Grammar::Ruby, src).unwrap();
        let tests: Vec<_> = facts
            .definitions
            .iter()
            .filter(|d| d.kind == "test")
            .map(|d| (d.path.as_str(), d.test))
            .collect();
        assert_eq!(
            tests,
            [
                ("\"MyApp::OrderService\"", true),
                ("\"MyApp::OrderService\"::\"#total\"", true),
                (
                    "\"MyApp::OrderService\"::\"#total\"::\"when discounted\"",
                    true
                ),
                (
                    "\"MyApp::OrderService\"::\"#total\"::\"when discounted\"::\"applies discount\"",
                    true
                ),
                (
                    "\"MyApp::OrderService\"::\"#total\"::\"when discounted\"::\"handles zero\"",
                    true
                ),
            ]
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn sql_extended_ddl_extracts_functions_procedures_triggers_types_views_and_schemas() {
        let mut parsers = Parsers::default();
        let sql = concat!(
            "CREATE SCHEMA IF NOT EXISTS app;\n",
            "CREATE SCHEMA billing AUTHORIZATION admin_role;\n",
            "CREATE SCHEMA AUTHORIZATION solo_role;\n\n",
            "CREATE TYPE app.order_status AS ENUM ('pending', 'paid');\n",
            "CREATE TYPE app.address AS (street TEXT, city TEXT);\n\n",
            "CREATE TABLE app.orders (\n",
            "  id INT PRIMARY KEY,\n",
            "  status app.order_status\n",
            ");\n\n",
            "CREATE VIEW app.open_orders AS\n",
            "SELECT id FROM app.orders;\n\n",
            "CREATE MATERIALIZED VIEW app.daily_totals AS\n",
            "SELECT COUNT(*) AS cnt FROM app.orders;\n\n",
            "CREATE OR REPLACE FUNCTION app.order_status_of(p_id INT)\n",
            "RETURNS app.order_status\n",
            "LANGUAGE plpgsql AS $$\n",
            "BEGIN\n",
            "  RETURN 'paid';\n",
            "END;\n",
            "$$;\n\n",
            "CREATE PROCEDURE app.close_order(p_id INT)\n",
            "LANGUAGE plpgsql AS $$\n",
            "BEGIN\n",
            "  UPDATE app.orders SET status = 'paid' WHERE id = p_id;\n",
            "END;\n",
            "$$;\n\n",
            "CREATE TRIGGER trg_orders_audit\n",
            "AFTER INSERT ON app.orders\n",
            "FOR EACH ROW\n",
            "EXECUTE FUNCTION app.order_status_of();\n",
        );
        let facts = parsers.parse(Grammar::Sql, sql).unwrap();
        let defs: Vec<_> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str()))
            .collect();
        assert_eq!(
            defs,
            [
                ("schema", "app"),
                ("schema", "billing"),
                ("schema", "solo_role"),
                ("enum", "app.order_status"),
                ("type", "app.address"),
                ("table", "app.orders"),
                ("view", "app.open_orders"),
                ("view", "app.daily_totals"),
                ("function", "app.order_status_of"),
                ("procedure", "app.close_order"),
                ("trigger", "trg_orders_audit"),
            ]
        );
        assert!(
            facts
                .references
                .iter()
                .any(|r| r.kind == Kind::Data && r.name == "app.orders")
        );
        for def in &facts.definitions {
            let slice = &sql[def.bytes.clone()];
            assert!(
                slice.starts_with("CREATE"),
                "expected exact CREATE statement bytes for {}: {slice:?}",
                def.name
            );
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn compiled_queries_are_cached_across_parsers_and_component_grammars() {
        let ts = Grammar::TypeScript.compiled().unwrap();
        let ts_again = Grammar::TypeScript.compiled().unwrap();
        assert!(std::ptr::eq(ts, ts_again));
        for component in [Grammar::Vue, Grammar::Svelte, Grammar::Astro] {
            assert!(
                std::ptr::eq(component.compiled().unwrap(), ts),
                "{component:?} should share TypeScript's cached query"
            );
        }
        assert!(!std::ptr::eq(Grammar::Tsx.compiled().unwrap(), ts));

        // Reusing one `Parsers` across languages (including embedded SQL switches)
        // must produce identical definitions and references to fresh instances.
        let ts_src =
            "export function fetchOrders() {\n  return \"SELECT id FROM app.orders\";\n}\n";
        let py_src = "def total(items):\n    return sum(items)\n";
        let mut shared = Parsers::default();
        let shared_ts = shared.parse(Grammar::TypeScript, ts_src).unwrap();
        let shared_py = shared.parse(Grammar::Python, py_src).unwrap();
        let shared_ts2 = shared.parse(Grammar::TypeScript, ts_src).unwrap();

        let fresh_ts = Parsers::default()
            .parse(Grammar::TypeScript, ts_src)
            .unwrap();
        let fresh_py = Parsers::default().parse(Grammar::Python, py_src).unwrap();

        assert_eq!(shared_ts.definitions.len(), fresh_ts.definitions.len());
        assert_eq!(shared_ts.references.len(), fresh_ts.references.len());
        assert_eq!(shared_ts2.definitions.len(), fresh_ts.definitions.len());
        assert_eq!(shared_ts2.references.len(), fresh_ts.references.len());
        assert_eq!(shared_py.definitions.len(), fresh_py.definitions.len());
        assert!(
            shared_ts
                .references
                .iter()
                .any(|r| r.kind == Kind::Data && r.name == "app.orders")
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn js_ts_barrel_reexports_dynamic_imports_require_and_alias_stems() {
        let mut parsers = Parsers::default();
        let src = concat!(
            "import DefaultAuth, { verify as checkAuth } from './auth/index.ts';\n",
            "export { foo } from './orders';\n",
            "export { bar as baz } from './billing/index';\n",
            "export * from './users';\n",
            "export * as shared from '../shared/index.js';\n",
            "import { helper } from '@/foo/bar/index.ts';\n",
            "const { qux, legacy: oldQux } = require('./qux');\n",
            "export async function load() {\n",
            "  const mod = await import('./lazy');\n",
            "  return [DefaultAuth, checkAuth, helper, qux, oldQux, mod];\n",
            "}\n",
        );
        for grammar in [Grammar::TypeScript, Grammar::Tsx] {
            let facts = parsers.parse(grammar, src).unwrap();
            let paths: Vec<_> = facts.imports.iter().map(|i| i.path.as_str()).collect();
            assert_eq!(
                paths,
                [
                    "./auth",
                    "./orders",
                    "./billing",
                    "./users",
                    "../shared",
                    "@/foo/bar",
                    "./qux",
                    "./lazy",
                ],
                "{grammar:?}"
            );
            let stems: Vec<_> = facts.imports.iter().map(Import::module_stem).collect();
            assert_eq!(
                stems,
                [
                    "auth",
                    "orders",
                    "billing",
                    "users",
                    "../shared",
                    "foo/bar",
                    "qux",
                    "lazy",
                ],
                "{grammar:?}"
            );
            assert_eq!(
                facts.imports[0]
                    .bindings
                    .get("DefaultAuth")
                    .map(String::as_str),
                Some("DefaultAuth")
            );
            assert_eq!(
                facts.imports[0]
                    .bindings
                    .get("checkAuth")
                    .map(String::as_str),
                Some("verify")
            );
            assert_eq!(
                facts.imports[1].bindings.get("foo").map(String::as_str),
                Some("foo")
            );
            assert_eq!(
                facts.imports[2].bindings.get("baz").map(String::as_str),
                Some("bar")
            );
            assert!(facts.imports[3].bindings.is_empty());
            assert_eq!(
                facts.imports[6].bindings.get("qux").map(String::as_str),
                Some("qux")
            );
            assert_eq!(
                facts.imports[6].bindings.get("oldQux").map(String::as_str),
                Some("legacy")
            );
        }

        // Plain JS also extracts barrel re-exports, dynamic import, and require.
        let js_src = concat!(
            "export { foo } from './orders';\n",
            "export * from './users/index.js';\n",
            "const lazy = () => import('./lazy');\n",
            "const qux = require('./qux/index');\n",
        );
        let js_facts = parsers.parse(Grammar::JavaScript, js_src).unwrap();
        let js_paths: Vec<_> = js_facts.imports.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(js_paths, ["./orders", "./users", "./lazy", "./qux"]);
    }

    #[cfg(feature = "lang-dotnet")]
    #[test]
    fn csharp_records_inheritance_attributes_and_qualified_receiver_calls() {
        let mut parsers = Parsers::default();
        let cs = concat!(
            "namespace App.Billing\n",
            "{\n",
            "    public interface IBillable {}\n",
            "    public record BaseEntity(int Id);\n",
            "    public record Invoice(int Id, decimal Total) : BaseEntity(Id), App.Billing.IBillable;\n",
            "    public record struct Money(decimal Amount) : System.IComparable<Money>;\n",
            "    [App.Security.Authorize]\n",
            "    public class CheckoutHandler : BaseHandler, IHandler<Invoice>\n",
            "    {\n",
            "        public CheckoutHandler() {}\n",
            "        [Xunit.Fact]\n",
            "        public void Handle(string payload)\n",
            "        {\n",
            "            var inv = System.Text.Json.JsonSerializer.Deserialize<Invoice>(payload);\n",
            "            App.Billing.InvoiceService.Charge(inv);\n",
            "            var svc = new App.Billing.AuditLogger();\n",
            "            svc?.Record(inv);\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        let facts = parsers.parse(Grammar::CSharp, cs).unwrap();
        let defs: Vec<_> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str(), d.test))
            .collect();
        assert!(defs.contains(&("module", "App.Billing", false)), "{defs:?}");
        assert!(
            defs.contains(&("interface", "IBillable", false)),
            "{defs:?}"
        );
        assert!(defs.contains(&("record", "BaseEntity", false)), "{defs:?}");
        assert!(defs.contains(&("record", "Invoice", false)), "{defs:?}");
        assert!(defs.contains(&("record", "Money", false)), "{defs:?}");
        assert!(
            defs.contains(&("class", "CheckoutHandler", false)),
            "{defs:?}"
        );
        assert!(defs.contains(&("constructor", "new", false)), "{defs:?}");
        assert!(defs.contains(&("method", "Handle", true)), "{defs:?}");

        let refs: Vec<_> = facts
            .references
            .iter()
            .map(|r| (r.kind, r.name.as_str()))
            .collect();
        // Qualified receiver + method tokens preserved without losing either.
        assert!(
            refs.contains(&(Kind::Reference, "JsonSerializer")),
            "{refs:?}"
        );
        assert!(refs.contains(&(Kind::Call, "Deserialize")), "{refs:?}");
        assert!(
            refs.contains(&(Kind::Reference, "InvoiceService")),
            "{refs:?}"
        );
        assert!(refs.contains(&(Kind::Call, "Charge")), "{refs:?}");
        assert!(refs.contains(&(Kind::Call, "Record")), "{refs:?}");
        // Qualified object creation and attributes.
        assert!(refs.contains(&(Kind::Reference, "AuditLogger")), "{refs:?}");
        assert!(refs.contains(&(Kind::Reference, "Authorize")), "{refs:?}");
        // Clean base-class and interface inheritance without `<T>` or namespace noise.
        assert!(refs.contains(&(Kind::Reference, "BaseEntity")), "{refs:?}");
        assert!(refs.contains(&(Kind::Reference, "IBillable")), "{refs:?}");
        assert!(refs.contains(&(Kind::Reference, "IComparable")), "{refs:?}");
        assert!(refs.contains(&(Kind::Reference, "BaseHandler")), "{refs:?}");
        assert!(refs.contains(&(Kind::Reference, "IHandler")), "{refs:?}");
        assert!(
            !refs
                .iter()
                .any(|(_, name)| name.contains('<') || name.contains('.')),
            "inheritance/qualified refs should emit clean identifiers: {refs:?}"
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn sql_dollar_quoted_functions_and_procedures_keep_full_span_and_body_tables() {
        let mut parsers = Parsers::default();
        let sql = concat!(
            "CREATE OR REPLACE FUNCTION app.reconcile_orders(p_since TIMESTAMPTZ)\n",
            "RETURNS INT\n",
            "AS $$\n",
            "DECLARE\n",
            "  v_count INT := 0;\n",
            "BEGIN\n",
            "  -- FROM ignored_comment_table\n",
            "  WITH active_ids AS (SELECT id FROM app.orders WHERE status = 'open')\n",
            "  SELECT COUNT(*) INTO v_count FROM active_ids;\n",
            "  IF v_count > 0 THEN\n",
            "    UPDATE app.orders SET status = 'reconciled' WHERE created_at >= p_since;\n",
            "    INSERT INTO app.audit_log(order_id, note)\n",
            "      SELECT o.id, 'SELECT * FROM ignored_string_table'\n",
            "      FROM app.orders o\n",
            "      JOIN app.customers c ON c.id = o.customer_id;\n",
            "  END IF;\n",
            "  DELETE FROM app.pending_queue WHERE processed = TRUE;\n",
            "  PERFORM EXTRACT(EPOCH FROM NOW());\n",
            "  RETURN v_count;\n",
            "END;\n",
            "$$ LANGUAGE plpgsql;\n\n",
            "CREATE OR REPLACE PROCEDURE app.archive_batch(p_id INT)\n",
            "AS $body$\n",
            "BEGIN\n",
            "  INSERT INTO app.order_archive SELECT * FROM app.orders WHERE id = p_id FOR UPDATE;\n",
            "  DELETE FROM app.orders WHERE id = p_id;\n",
            "END;\n",
            "$body$ LANGUAGE plpgsql;\n\n",
            "CREATE TABLE app.after_routines (\n",
            "  id INT PRIMARY KEY\n",
            ");\n",
        );
        let facts = parsers.parse(Grammar::Sql, sql).unwrap();
        let fn_idx = facts
            .definitions
            .iter()
            .position(|d| d.kind == "function" && d.name == "app.reconcile_orders")
            .expect("missing app.reconcile_orders");
        let fn_def = &facts.definitions[fn_idx];
        assert_eq!(fn_def.start, 1);
        assert_eq!(fn_def.end, 21);
        let fn_slice = &sql[fn_def.bytes.clone()];
        assert!(
            fn_slice.starts_with("CREATE OR REPLACE FUNCTION app.reconcile_orders")
                && fn_slice.ends_with("$$ LANGUAGE plpgsql;"),
            "function span cut off prematurely: {fn_slice:?}"
        );

        let proc_idx = facts
            .definitions
            .iter()
            .position(|d| d.kind == "procedure" && d.name == "app.archive_batch")
            .expect("missing app.archive_batch");
        let proc_def = &facts.definitions[proc_idx];
        assert_eq!(proc_def.start, 23);
        assert_eq!(proc_def.end, 29);
        assert!(sql[proc_def.bytes.clone()].ends_with("$body$ LANGUAGE plpgsql;"));

        // Trailing DDL after PL/pgSQL dollar-quoted routines must still parse cleanly.
        assert!(
            facts
                .definitions
                .iter()
                .any(|d| d.kind == "table" && d.name == "app.after_routines"),
            "trailing CREATE TABLE lost after PL/pgSQL routine: {:?}",
            facts.definitions
        );

        let fn_tables: Vec<_> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Data && r.from == Some(fn_idx))
            .map(|r| r.name.as_str())
            .collect();
        for expected in [
            "app.orders",
            "app.audit_log",
            "app.customers",
            "app.pending_queue",
        ] {
            assert!(
                fn_tables.contains(&expected),
                "missing {expected} in {fn_tables:?}"
            );
        }
        for forbidden in [
            "ignored_comment_table",
            "ignored_string_table",
            "active_ids",
            "now",
        ] {
            assert!(
                !fn_tables.contains(&forbidden),
                "unexpected false-positive table {forbidden} in {fn_tables:?}"
            );
        }

        let proc_tables: Vec<_> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Data && r.from == Some(proc_idx))
            .map(|r| r.name.as_str())
            .collect();
        assert!(
            proc_tables.contains(&"app.order_archive"),
            "{proc_tables:?}"
        );
        assert!(proc_tables.contains(&"app.orders"), "{proc_tables:?}");
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn fixtures_mixed_polyglot_extraction_remains_intact() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/mixed");
        let mut parsers = Parsers::default();

        let orders_ts = std::fs::read_to_string(root.join("frontend/orders.ts")).unwrap();
        let ts_facts = parsers.parse(Grammar::TypeScript, &orders_ts).unwrap();
        assert!(ts_facts.definitions.iter().any(|d| d.name == "fetchOrders"));
        assert_eq!(ts_facts.imports.len(), 1);
        assert_eq!(ts_facts.imports[0].path, "./format.js");
        assert_eq!(ts_facts.imports[0].module_stem(), "format");
        assert_eq!(
            ts_facts.imports[0]
                .bindings
                .get("formatOrder")
                .map(String::as_str),
            Some("formatOrder")
        );
        assert!(
            ts_facts
                .references
                .iter()
                .any(|r| r.kind == Kind::Route && r.name == "/api/orders")
        );

        let orders_py = std::fs::read_to_string(root.join("backend/orders.py")).unwrap();
        let py_facts = parsers.parse(Grammar::Python, &orders_py).unwrap();
        assert!(
            py_facts
                .routes
                .iter()
                .any(|r| r.method == Some(HttpMethod::Get) && r.path == "/api/orders")
        );
        assert!(
            py_facts
                .references
                .iter()
                .any(|r| r.kind == Kind::Data && r.name == "purchase_orders")
        );

        let schema_sql = std::fs::read_to_string(root.join("db/schema.sql")).unwrap();
        let sql_facts = parsers.parse(Grammar::Sql, &schema_sql).unwrap();
        assert!(
            sql_facts
                .definitions
                .iter()
                .any(|d| d.kind == "table" && d.name == "purchase_orders")
        );
    }

    #[test]
    fn fast_path_normalizers_handle_case_insensitive_extensions_and_sql_names() {
        assert_eq!(Grammar::for_file("App.TSX"), Some(Grammar::Tsx));
        assert_eq!(Grammar::for_file("Program.CS"), Some(Grammar::CSharp));
        assert_eq!(Grammar::for_file("schema.SQL"), Some(Grammar::Sql));
        assert_eq!(Grammar::for_file("archive.UNKNOWNEXTLONG"), None);
        assert!(matches!(
            sql_name_cow("app.orders"),
            Cow::Borrowed("app.orders")
        ));
        assert_eq!(sql_name_cow("\"App\".\"Orders\"").as_ref(), "app.orders");
        assert_eq!(normalize_js_module_stem("./foo/index.tsx"), "foo");
        assert_eq!(
            normalize_js_module_stem("@/billing/orders/index"),
            "billing/orders"
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn sql_dollar_quoted_body_handles_non_ascii_utf8_identifiers_and_punctuation() {
        let mut parsers = Parsers::default();
        let sql = concat!(
            "CREATE OR REPLACE FUNCTION app.sync_café(p_note text) RETURNS void AS $$\n",
            "BEGIN\n",
            "  SELECT café\u{00a0}— «€» FROM app.orders;\n",
            "  INSERT INTO app.audit_log(über_col) VALUES (café);\n",
            "END;\n",
            "$$ LANGUAGE plpgsql;\n",
        );
        let facts = parsers.parse(Grammar::Sql, sql).unwrap();
        let fn_idx = facts
            .definitions
            .iter()
            .position(|d| d.kind == "function" && d.name.starts_with("app.sync_caf"))
            .expect("dollar-quoted routine should be extracted without panicking");
        let tables: Vec<_> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Data && r.from == Some(fn_idx))
            .map(|r| r.name.as_str())
            .collect();
        assert!(tables.contains(&"app.orders"), "{tables:?}");
        assert!(tables.contains(&"app.audit_log"), "{tables:?}");
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn sql_foreign_keys_views_triggers_migrations_enums_and_error_recovery() {
        let mut parsers = Parsers::default();
        let sql = concat!(
            "CREATE TYPE app.order_status AS ENUM ('pending', 'paid');\n",
            "CREATE TABLE app.customers (\n",
            "  id INT PRIMARY KEY\n",
            ");\n",
            "CREATE TABLE app.purchase_orders (\n",
            "  order_id INT PRIMARY KEY,\n",
            "  status app.order_status NOT NULL,\n",
            "  customer_id INT REFERENCES app.customers(id)\n",
            ");\n",
            "CREATE TABLE app.order_items (\n",
            "  item_id INT PRIMARY KEY,\n",
            "  order_id INT REFERENCES app.purchase_orders ON DELETE CASCADE\n",
            ");\n",
            "CREATE TABLE app.shipments (\n",
            "  shipment_id INT PRIMARY KEY,\n",
            "  order_id INT,\n",
            "  CONSTRAINT fk_ship_order FOREIGN KEY (order_id) REFERENCES app.purchase_orders(order_id)\n",
            ");\n",
            "CREATE OR REPLACE TEMP VIEW IF NOT EXISTS app.active_orders AS\n",
            "SELECT o.order_id, c.id FROM app.purchase_orders o JOIN app.customers c ON c.id = o.customer_id;\n",
            "CREATE MATERIALIZED VIEW IF NOT EXISTS app.order_rollup AS\n",
            "SELECT o.order_id, i.item_id FROM app.purchase_orders o LEFT JOIN app.order_items i ON i.order_id = o.order_id;\n",
            "CREATE OR REPLACE FUNCTION app.notify_audit() RETURNS VOID AS $$\n",
            "BEGIN\n",
            "  PERFORM 1;\n",
            "END;\n",
            "$$ LANGUAGE plpgsql;\n",
            "CREATE OR REPLACE FUNCTION app.audit_order_change() RETURNS TRIGGER AS $$\n",
            "BEGIN\n",
            "  INSERT INTO app.audit_log(order_id) VALUES (NEW.order_id);\n",
            "  PERFORM app.notify_audit();\n",
            "  RETURN NEW;\n",
            "END;\n",
            "$$ LANGUAGE plpgsql;\n",
            "CREATE OR REPLACE TRIGGER trg_orders_audit\n",
            "AFTER INSERT ON app.purchase_orders\n",
            "FOR EACH ROW\n",
            "EXECUTE FUNCTION app.audit_order_change();\n",
            "CREATE TRIGGER trg_orders_only\n",
            "BEFORE UPDATE ON ONLY app.purchase_orders\n",
            "FOR EACH ROW\n",
            "EXECUTE PROCEDURE app.audit_order_change();\n",
            "ALTER TABLE IF EXISTS ONLY app.purchase_orders ADD COLUMN note TEXT;\n",
            "ALTER TABLE app.order_items ADD FOREIGN KEY (order_id) REFERENCES app.customers(id);\n",
            "CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS idx_orders_customer ON ONLY app.purchase_orders (customer_id);\n",
            "GRANT REFERENCES ON TABLE app.purchase_orders TO readonly_role;\n",
        );
        let facts = parsers.parse(Grammar::Sql, sql).unwrap();
        let def_idx = |kind: &str, name: &str| {
            facts
                .definitions
                .iter()
                .position(|d| d.kind == kind && d.name == name)
                .unwrap_or_else(|| {
                    panic!(
                        "missing SQL definition ({kind}, {name}) in {:?}",
                        facts
                            .definitions
                            .iter()
                            .map(|d| (&d.kind, &d.name))
                            .collect::<Vec<_>>()
                    )
                })
        };
        let _enum_id = def_idx("enum", "app.order_status");
        let _cust_id = def_idx("table", "app.customers");
        let po_id = def_idx("table", "app.purchase_orders");
        let items_id = def_idx("table", "app.order_items");
        let ship_id = def_idx("table", "app.shipments");
        let active_v = def_idx("view", "app.active_orders");
        let rollup_v = def_idx("view", "app.order_rollup");
        let audit_fn = def_idx("function", "app.audit_order_change");
        let trg_audit = def_idx("trigger", "trg_orders_audit");
        let trg_only = def_idx("trigger", "trg_orders_only");

        let has_ref = |from: Option<usize>, kind: Kind, name: &str| {
            facts
                .references
                .iter()
                .any(|r| r.from == from && r.kind == kind && r.name == name)
        };
        // Inline FK + custom enum type inside CREATE TABLE purchase_orders.
        assert!(has_ref(Some(po_id), Kind::Data, "app.customers"));
        assert!(has_ref(Some(po_id), Kind::Reference, "app.order_status"));
        // Shorthand PostgreSQL FK without `(col)` and named table-level FK constraint.
        assert!(has_ref(Some(items_id), Kind::Data, "app.purchase_orders"));
        assert!(has_ref(Some(ship_id), Kind::Data, "app.purchase_orders"));
        // Views emit references to both FROM and JOIN tables.
        assert!(has_ref(Some(active_v), Kind::Data, "app.purchase_orders"));
        assert!(has_ref(Some(active_v), Kind::Data, "app.customers"));
        assert!(has_ref(Some(rollup_v), Kind::Data, "app.purchase_orders"));
        assert!(has_ref(Some(rollup_v), Kind::Data, "app.order_items"));
        // Dollar-quoted routine body emits both table write and PERFORM call.
        assert!(has_ref(Some(audit_fn), Kind::Data, "app.audit_log"));
        assert!(has_ref(Some(audit_fn), Kind::Call, "app.notify_audit"));
        // Triggers emit table ref (ON / ON ONLY) and function/procedure call (EXECUTE).
        assert!(has_ref(Some(trg_audit), Kind::Data, "app.purchase_orders"));
        assert!(has_ref(
            Some(trg_audit),
            Kind::Call,
            "app.audit_order_change"
        ));
        assert!(has_ref(Some(trg_only), Kind::Data, "app.purchase_orders"));
        assert!(has_ref(
            Some(trg_only),
            Kind::Call,
            "app.audit_order_change"
        ));
        // Top-level migrations: ALTER TABLE, ALTER TABLE ADD FOREIGN KEY, CREATE UNIQUE INDEX.
        assert!(has_ref(None, Kind::Data, "app.purchase_orders"));
        assert!(has_ref(None, Kind::Data, "app.order_items"));
        assert!(has_ref(None, Kind::Data, "app.customers"));
        // `GRANT REFERENCES ON TABLE ...` must never create a bogus `table` reference.
        assert!(!facts.references.iter().any(|r| r.name == "table"));
    }

    #[test]
    fn helm_chart_roots_ignores_nested_templates_chart_yaml() {
        let files: BTreeSet<String> = [
            "mychart/Chart.yaml",
            "mychart/templates/Chart.yaml",
            "mychart/templates/sub/Chart.yaml",
            "mychart\\templates\\deep\\sub\\Chart.yml",
            "templates/sub/Chart.yaml",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();

        let roots = helm_chart_roots(&files);
        assert_eq!(roots, BTreeSet::from(["mychart".to_owned()]));
        assert_eq!(
            helm_file_role("mychart/templates/sub/deploy.yaml", &roots),
            Some(("mychart".to_owned(), HelmRole::Template))
        );
    }

    #[cfg(feature = "lang-infra")]
    #[test]
    fn hcl_inline_comments_in_references_and_module_sources() {
        let mut parsers = Parsers::default();
        let hcl = concat!(
            "module /* c0 */ \"vpc\" {\n",
            "  source /* c1 */ = /* c2 */ \"./modules/vpc\"\n",
            "  region = var . /* c3 */ region\n",
            "  ami    = data . /* c4 */ aws_ami . /* c5 */ ubuntu.id\n",
            "}\n",
        );
        let facts = parsers.parse(Grammar::Hcl, hcl).unwrap();
        assert!(
            facts.definitions.iter().any(|d| d.name == "module.vpc"),
            "defs: {:?}",
            facts.definitions
        );
        let imports: Vec<_> = facts.imports.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(imports, vec!["./modules/vpc"]);
        let refs: Vec<_> = facts.references.iter().map(|r| r.name.as_str()).collect();
        assert!(refs.contains(&"var.region"), "refs: {refs:?}");
        assert!(refs.contains(&"data.aws_ami.ubuntu"), "refs: {refs:?}");
    }

    #[test]
    fn helm_values_multiline_scalars_and_indentless_sequences() {
        let yaml = concat!(
            "description: \"hello\n",     // L1
            "  fake: 1\"\n",              // L2
            "summary: plain text\n",      // L3
            "  fake_plain: 2\n",          // L4
            "image: # container image\n", // L5
            "  repo: nginx\n",            // L6
            "env:\n",                     // L7
            "- name: FOO\n",              // L8
            "  value: bar\n",             // L9
            "- name: BAZ\n",              // L10
            "  value: qux\n",             // L11
            "server:\n",                  // L12
            "  args:\n",                  // L13
            "  - \"--port\"\n",           // L14
            "  - \"8080\"\n",             // L15
            "  replicas: 2\n",            // L16
        );
        let facts = parse_helm("chart".into(), HelmRole::Values, yaml);
        let spans: Vec<(&str, usize, usize)> = facts
            .definitions
            .iter()
            .map(|d| (d.name.as_str(), d.start, d.end))
            .collect();
        assert_eq!(
            spans,
            vec![
                ("values.description", 1, 2),
                ("values.summary", 3, 4),
                ("values.image", 5, 6),
                ("values.image.repo", 6, 6),
                ("values.env", 7, 11),
                ("values.server", 12, 16),
                ("values.server.args", 13, 15),
                ("values.server.replicas", 16, 16),
            ]
        );
    }

    #[test]
    fn helm_template_glued_assignment_and_comment_trim_dash() {
        let tpl = concat!(
            "{{- $x:=.Values.nospace -}}\n",
            "{{- $x=.Values.reassigned -}}\n",
            "{{- $h:=include \"my.helper\" . -}}\n",
            "{{- /* {{ .Values.commented }} */-}}\n",
            "{{-/* {{ .Values.commented2 }} */-}}\n",
        );
        let facts = parse_helm("chart".into(), HelmRole::Template, tpl);
        let refs: Vec<(Kind, &str, usize)> = facts
            .references
            .iter()
            .map(|r| (r.kind, r.name.as_str(), r.line))
            .collect();
        assert_eq!(
            refs,
            vec![
                (Kind::Reference, "values.nospace", 1),
                (Kind::Reference, "values.reassigned", 2),
                (Kind::Call, "my.helper", 3),
            ]
        );
        // Verify stripping `*/-}}` leaves zero stray `-` tokens.
        assert!(tokenize_helm_action(strip_helm_action_trim("- /* comment */-"), 1).is_empty());
        assert!(tokenize_helm_action(strip_helm_action_trim("-/* comment */-"), 1).is_empty());
    }
    /// `(kind, name, qualifier, target name)` of every reference, for asserts.
    #[allow(dead_code)]
    fn reference_rows(facts: &Facts) -> Vec<(Kind, String, Option<String>, Option<String>)> {
        facts
            .references
            .iter()
            .map(|reference| {
                (
                    reference.kind,
                    reference.name.clone(),
                    reference.qualifier.clone(),
                    reference
                        .target
                        .map(|target| facts.definitions[target].path.clone()),
                )
            })
            .collect()
    }

    #[allow(dead_code)]
    fn owner_of<'a>(facts: &'a Facts, reference: &Reference) -> Option<&'a str> {
        reference
            .from
            .map(|from| facts.definitions[from].path.as_str())
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn cpp_base_classes_are_implementation_references_of_the_derived_class() {
        let mut parsers = Parsers::default();
        let cpp = concat!(
            "namespace ns { class A {}; template <typename T> class Base {}; namespace deep { class C {}; } }\n",
            "class A {};\n",
            "template <typename T> class Base {};\n",
            "class Plain : public A {};\n",
            "class Many : public ns::A, protected Base<int>, private ns::Base<A, Plain>, ns::deep::C {};\n",
            "template <typename T> class Templ : public Base<T> {};\n",
            "struct Data : A { int value; };\n",
        );
        let facts = parsers.parse(Grammar::Cpp, cpp).unwrap();
        let bases: Vec<(&str, &str)> = facts
            .references
            .iter()
            .filter(|reference| reference.kind == Kind::Reference)
            .filter_map(|reference| Some((owner_of(&facts, reference)?, reference.name.as_str())))
            .collect();
        for expected in [
            ("Plain", "A"),
            ("Many", "A"),
            ("Many", "Base"),
            ("Many", "C"),
            ("Templ", "Base"),
            ("Data", "A"),
        ] {
            assert!(bases.contains(&expected), "{expected:?} in {bases:?}");
        }
        // Template arguments and namespaces around a base are not bases.
        for absent in [
            ("Many", "Plain"),
            ("Many", "ns"),
            ("Many", "deep"),
            ("Templ", "T"),
        ] {
            assert!(!bases.contains(&absent), "{absent:?} in {bases:?}");
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn typescript_signature_members_are_definitions_and_typed_receivers_qualify_calls() {
        let mut parsers = Parsers::default();
        let ts = concat!(
            "type Port = { cb: () => void; name: string; send(msg: string): void; later?: (x: number) => Promise<void> };\n",
            "interface Svc { run(): void; stop: (code: number) => void; label: string }\n",
            "export function use(svc: Svc, obj: any, port: Port) {\n",
            "  svc.run();\n",
            "  obj.run();\n",
            "  port.cb();\n",
            "  const typed: Svc = make();\n",
            "  typed.stop(1);\n",
            "  const untyped = make();\n",
            "  untyped.run();\n",
            "  [1].forEach((svc) => svc.run());\n",
            "}\n",
            "class App {\n",
            "  private port: Port;\n",
            "  constructor(private readonly svc: Svc, plain: Svc) { this.port = make(); }\n",
            "  go() { this.port.cb(); this.svc.run(); }\n",
            "  later() { function inner(this: any) { this.port.cb(); } }\n",
            "  other() { this.other.run(); this.plain.run(); obj.run(); }\n",
            "}\n",
        );
        let facts = parsers.parse(Grammar::TypeScript, ts).unwrap();
        let defs: Vec<(&str, &str)> = facts
            .definitions
            .iter()
            .map(|definition| (definition.kind.as_str(), definition.path.as_str()))
            .collect();
        for expected in [
            ("method", "Port::cb"),
            ("method", "Port::send"),
            ("method", "Port::later"),
            ("method", "Svc::run"),
            ("method", "Svc::stop"),
        ] {
            assert!(defs.contains(&expected), "{expected:?} in {defs:?}");
        }
        // A property that is not a function is not a definition.
        assert!(
            !defs
                .iter()
                .any(|(_, path)| matches!(*path, "Port::name" | "Svc::label")),
            "{defs:?}"
        );
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|reference| reference.kind == Kind::Call)
            .map(|reference| {
                (
                    reference.line,
                    reference.name.as_str(),
                    reference.qualifier.as_deref(),
                )
            })
            .collect();
        for expected in [
            (4, "run", Some("Svc")),
            (5, "run", None),
            (6, "cb", Some("Port")),
            (8, "stop", Some("Svc")),
            (10, "run", None),
            // The arrow's own parameter shadows the typed one.
            (11, "run", None),
            (16, "cb", Some("Port")),
            (16, "run", Some("Svc")),
            // A plain function has a `this` of its own.
            (17, "cb", None),
            // Undeclared properties and plain constructor parameters give no type.
            (18, "run", None),
        ] {
            assert!(calls.contains(&expected), "{expected:?} in {calls:?}");
        }
        assert!(
            !calls
                .iter()
                .any(|&(line, _, qualifier)| line == 18 && qualifier.is_some()),
            "{calls:?}"
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn python_local_bindings_shadow_module_callables_and_nested_defs_bind_calls() {
        let mut parsers = Parsers::default();
        let py = concat!(
            "from helpers import load, save, make\n",
            "\n",
            "def run(load, items, *rest, key=None, **options):\n",
            "    load()\n",
            "    for save in items:\n",
            "        save()\n",
            "    rest()\n",
            "    options()\n",
            "    key()\n",
            "\n",
            "def outer():\n",
            "    def load():\n",
            "        return 1\n",
            "    load()\n",
            "    helper = make()\n",
            "    helper()\n",
            "    def inner():\n",
            "        load()\n",
            "        make()\n",
            "    with open('x') as handle:\n",
            "        handle()\n",
            "    return [fn() for fn in (save,)]\n",
            "\n",
            "def global_user():\n",
            "    global load\n",
            "    load()\n",
            "\n",
            "def defaults(load=load()):\n",
            "    return load()\n",
            "\n",
            "class Box:\n",
            "    save = staticmethod(save)\n",
            "    def method(self):\n",
            "        return save()\n",
            "\n",
            "def plain():\n",
            "    load()\n",
            "    (lambda make: make())(1)\n",
            "    if (found := make()):\n",
            "        found()\n",
            "    try:\n",
            "        pass\n",
            "    except Exception as error:\n",
            "        error()\n",
            "    make()\n",
        );
        let facts = parsers.parse(Grammar::Python, py).unwrap();
        let calls: Vec<(usize, &str, Option<String>)> = facts
            .references
            .iter()
            .filter(|reference| reference.kind == Kind::Call)
            .map(|reference| {
                (
                    reference.line,
                    reference.name.as_str(),
                    reference
                        .target
                        .map(|target| facts.definitions[target].path.clone()),
                )
            })
            .collect();
        // Parameters, loop variables, locals, `with` and `except` targets,
        // comprehension variables, lambda parameters and walrus names are no
        // definition's.
        for line in [4, 6, 7, 8, 9, 16, 21, 22, 29, 38, 40, 44] {
            assert!(
                !calls.iter().any(|call| call.0 == line),
                "line {line} in {calls:?}"
            );
        }
        for expected in [
            // A nested `def` binds the call, also in a function nested deeper.
            (14, "load", Some("outer::load".to_owned())),
            (18, "load", Some("outer::load".to_owned())),
            (19, "make", None),
            // `global` hands the name to the module.
            (26, "load", None),
            // A default runs outside the function, where `load` is the
            // import; in the body the parameter shadows it.
            (28, "load", None),
            // A class body does not enclose its methods.
            (34, "save", None),
            (37, "load", None),
            (45, "make", None),
        ] {
            assert!(calls.contains(&expected), "{expected:?} in {calls:?}");
        }
    }

    #[cfg(feature = "lang-dotnet")]
    #[test]
    fn csharp_nested_types_are_named_through_their_enclosing_type() {
        let mut parsers = Parsers::default();
        let cs = concat!(
            "namespace App.Shop\n",
            "{\n",
            "    public class Outer\n",
            "    {\n",
            "        public class Inner { public void Go() {} }\n",
            "        public enum Mode { On }\n",
            "        public struct Deep { public record Leaf(int X); }\n",
            "        public void Use()\n",
            "        {\n",
            "            var a = new Inner();\n",
            "            Outer.Inner b = null;\n",
            "            Mode m = default;\n",
            "            var l = new Deep.Leaf(1);\n",
            "        }\n",
            "    }\n",
            "    public class Inner {}\n",
            "    public class Other\n",
            "    {\n",
            "        public void F()\n",
            "        {\n",
            "            var c = new Inner();\n",
            "            var d = new Outer.Inner();\n",
            "            var e = new App.Shop.Outer.Inner();\n",
            "        }\n",
            "    }\n",
            "}\n",
        );
        let facts = parsers.parse(Grammar::CSharp, cs).unwrap();
        let defs: Vec<(&str, &str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str(), d.path.as_str()))
            .collect();
        for expected in [
            ("class", "Outer", "App.Shop::Outer"),
            ("class", "Outer.Inner", "App.Shop::Outer::Inner"),
            ("enum", "Outer.Mode", "App.Shop::Outer::Mode"),
            ("struct", "Outer.Deep", "App.Shop::Outer::Deep"),
            ("record", "Outer.Deep.Leaf", "App.Shop::Outer::Deep::Leaf"),
            ("class", "Inner", "App.Shop::Inner"),
            ("method", "Go", "App.Shop::Outer::Inner::Go"),
        ] {
            assert!(defs.contains(&expected), "{expected:?} in {defs:?}");
        }
        let rows = reference_rows(&facts);
        let at = |line: usize| -> Vec<(String, Option<String>, Option<String>)> {
            facts
                .references
                .iter()
                .zip(&rows)
                .filter(|(reference, _)| {
                    reference.line == line && reference.kind == Kind::Reference
                })
                .map(|(_, row)| (row.1.clone(), row.2.clone(), row.3.clone()))
                .collect()
        };
        let has = |line: usize, name: &str, qualifier: Option<&str>, target: Option<&str>| {
            let found = at(line);
            assert!(
                found.iter().any(|row| row.0 == name
                    && row.1.as_deref() == qualifier
                    && row.2.as_deref() == target),
                "line {line}: ({name}, {qualifier:?}, {target:?}) in {found:?}"
            );
        };
        has(10, "Inner", None, Some("App.Shop::Outer::Inner"));
        has(11, "Inner", Some("Outer"), None);
        has(12, "Mode", None, Some("App.Shop::Outer::Mode"));
        has(13, "Leaf", Some("Outer.Deep"), None);
        // Outside `Outer`, a bare `Inner` is the namespace's own.
        has(21, "Inner", None, None);
        has(22, "Inner", Some("Outer"), None);
        has(23, "Inner", Some("App.Shop.Outer"), None);
    }

    #[test]
    fn feature_flags_control_grammar_availability_and_mask() {
        assert_eq!(
            Grammar::Python.is_available(),
            Grammar::Python.language().is_some()
        );
        assert_eq!(
            Grammar::Java.is_available(),
            Grammar::Java.language().is_some()
        );
        assert_eq!(
            Grammar::CSharp.is_available(),
            Grammar::CSharp.language().is_some()
        );
        assert_eq!(
            Grammar::Swift.is_available(),
            Grammar::Swift.language().is_some()
        );
        assert_eq!(
            Grammar::Ruby.is_available(),
            Grammar::Ruby.language().is_some()
        );
        assert_eq!(
            Grammar::Zig.is_available(),
            Grammar::Zig.language().is_some()
        );
        assert_eq!(
            Grammar::Hcl.is_available(),
            Grammar::Hcl.language().is_some()
        );
        assert_eq!(
            ENABLED_GRAMMARS_MASK == ALL_GRAMMARS_MASK,
            cfg!(all(
                feature = "lang-core",
                feature = "lang-jvm",
                feature = "lang-dotnet",
                feature = "lang-apple",
                feature = "lang-web",
                feature = "lang-systems",
                feature = "lang-infra",
            ))
        );
        if !Grammar::Java.is_available() {
            assert_eq!(Grammar::detect("Main.java", "class Main {}"), None);
            assert!(
                Parsers::default()
                    .parse(Grammar::Java, "class Main {}")
                    .is_err()
            );
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn go_method_owners_receivers_and_imports_are_extracted() {
        let mut parsers = Parsers::default();
        let src = concat!(
            "package srv\n\n",
            "import (\n",
            "\t\"fmt\"\n",
            "\tb \"example.com/app/billing\"\n",
            "\t. \"example.com/app/common\"\n",
            "\t_ \"example.com/app/side\"\n",
            ")\n\n",
            "type Repo struct{}\n",
            "func (r *Repo) Find() {}\n",
            "type Server struct { repo *Repo }\n",
            "type Store[T any] struct{}\n",
            "func (s *Store[T]) Get() {}\n",
            "func (Server) Ping() {}\n",
            "func (s *Server) Close() {}\n",
            "func (s *Server) Save() {\n",
            "\ts.Close()\n",
            "\ts.repo.Find()\n",
            "\tlocal := &Server{}\n",
            "\tlocal.Close()\n",
            "\tp := new(Server)\n",
            "\tp.Close()\n",
            "\tvar q *Server\n",
            "\tq.Close()\n",
            "\tunknown := makeThing()\n",
            "\tunknown.Close()\n",
            "\tb.Charge()\n",
            "\tfmt.Println(\"ok\")\n",
            "}\n",
            "func useParam(srv *Server) {\n",
            "\tsrv.Save()\n",
            "}\n",
        );
        let facts = parsers.parse(Grammar::Go, src).unwrap();
        let defs: Vec<(&str, &str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str(), d.path.as_str()))
            .collect();
        for expected in [
            ("method", "Find", "Repo::Find"),
            ("method", "Get", "Store::Get"),
            ("method", "Ping", "Server::Ping"),
            ("method", "Close", "Server::Close"),
            ("method", "Save", "Server::Save"),
        ] {
            assert!(defs.contains(&expected), "missing {expected:?} in {defs:?}");
        }

        let imports: Vec<(&str, bool, Option<&str>)> = facts
            .imports
            .iter()
            .map(|i| (i.path.as_str(), i.wildcard, i.namespace.as_deref()))
            .collect();
        assert_eq!(
            imports,
            vec![
                ("fmt", false, Some("fmt")),
                ("example.com/app/billing", false, Some("b")),
                ("example.com/app/common", true, None),
                ("example.com/app/side", false, None),
            ]
        );

        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            (18, "Close", Some("Server")),
            (19, "Find", Some("Repo")),
            (21, "Close", Some("Server")),
            (23, "Close", Some("Server")),
            (25, "Close", Some("Server")),
            (27, "Close", None),
            (28, "Charge", Some("b")),
            (29, "Println", Some("fmt")),
            (32, "Save", Some("Server")),
        ] {
            assert!(
                calls.contains(&expected),
                "missing {expected:?} in {calls:?}"
            );
        }
    }

    #[cfg(all(
        feature = "lang-core",
        feature = "lang-jvm",
        feature = "lang-dotnet",
        feature = "lang-apple",
        feature = "lang-web"
    ))]
    #[test]
    fn polyglot_self_constructor_and_static_call_qualifiers() {
        let mut parsers = Parsers::default();

        // JS/TS: `this.m()`, `this.repo = new Repo()`, `const svc = new OrderService()`, static & namespace.
        let ts = concat!(
            "import * as auth from './auth';\n",
            "class OrderService {\n",
            "  constructor() { this.repo = new Repo(); }\n",
            "  save() { this.validate(); this.repo.persist(); }\n",
            "  validate() {}\n",
            "  static create() {}\n",
            "}\n",
            "function run(u) {\n",
            "  const svc = new OrderService();\n",
            "  svc.save();\n",
            "  OrderService.create();\n",
            "  auth.verify();\n",
            "  u.save();\n",
            "}\n",
        );
        let ts_facts = parsers.parse(Grammar::TypeScript, ts).unwrap();
        let ts_calls: Vec<(&str, Option<&str>)> = ts_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            ("validate", Some("OrderService")),
            ("persist", Some("Repo")),
            ("save", Some("OrderService")),
            ("create", Some("OrderService")),
            ("verify", Some("auth")),
            ("save", None),
        ] {
            assert!(
                ts_calls.contains(&expected),
                "ts missing {expected:?} in {ts_calls:?}"
            );
        }

        // Python: `self.m()`, `cls.create()`, `self.repo: Repo`, `svc = OrderService()`, `import pkg.mod as m`.
        let py = concat!(
            "import pkg.mod as m\n",
            "from pkg.other import *\n",
            "class OrderService:\n",
            "    def __init__(self):\n",
            "        self.repo: Repo = make()\n",
            "    def save(self, other: AuditService, raw):\n",
            "        self.validate()\n",
            "        self.repo.persist()\n",
            "        other.log()\n",
            "        raw.save()\n",
            "    @classmethod\n",
            "    def build(cls):\n",
            "        cls.create()\n",
            "def main():\n",
            "    svc = OrderService()\n",
            "    svc.save()\n",
            "    OrderService.create()\n",
            "    m.helper()\n",
        );
        let py_facts = parsers.parse(Grammar::Python, py).unwrap();
        assert_eq!(py_facts.imports[0].namespace.as_deref(), Some("m"));
        assert!(py_facts.imports[1].wildcard);
        let py_calls: Vec<(&str, Option<&str>)> = py_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            ("validate", Some("OrderService")),
            ("persist", Some("Repo")),
            ("log", Some("AuditService")),
            ("save", None),
            ("create", Some("OrderService")),
            ("save", Some("OrderService")),
            ("helper", Some("m")),
        ] {
            assert!(
                py_calls.contains(&expected),
                "py missing {expected:?} in {py_calls:?}"
            );
        }

        // Java, C#, Kotlin, Swift, PHP, Ruby
        let java = concat!(
            "class OrderService {\n",
            "  private Repo repo;\n",
            "  void save() { this.validate(); this.repo.persist(); var s = new AuditService(); s.log(); AuditService.boot(); }\n",
            "  void validate() {}\n",
            "}\n",
        );
        let j_facts = parsers.parse(Grammar::Java, java).unwrap();
        let j_calls: Vec<(&str, Option<&str>)> = j_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            ("validate", Some("OrderService")),
            ("persist", Some("Repo")),
            ("log", Some("AuditService")),
            ("boot", Some("AuditService")),
        ] {
            assert!(j_calls.contains(&expected), "java {j_calls:?}");
        }

        let php = concat!(
            "<?php\n",
            "class OrderService {\n",
            "  public function __construct(private Repo $repo) {}\n",
            "  public function save(): void {\n",
            "    $this->validate();\n",
            "    $this->repo->persist();\n",
            "    $svc = new AuditService();\n",
            "    $svc->log();\n",
            "    AuditService::boot();\n",
            "  }\n",
            "}\n",
        );
        let php_facts = parsers.parse(Grammar::Php, php).unwrap();
        let php_calls: Vec<(&str, Option<&str>)> = php_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            ("validate", Some("OrderService")),
            ("persist", Some("Repo")),
            ("log", Some("AuditService")),
            ("boot", Some("AuditService")),
        ] {
            assert!(php_calls.contains(&expected), "php {php_calls:?}");
        }

        let kt = concat!(
            "class OrderService(private val repo: Repo) {\n",
            "  fun save() {\n",
            "    this.validate()\n",
            "    this.repo.persist()\n",
            "    val svc = AuditService()\n",
            "    svc.log()\n",
            "  }\n",
            "}\n",
        );
        let kt_facts = parsers.parse(Grammar::Kotlin, kt).unwrap();
        let kt_calls: Vec<(&str, Option<&str>)> = kt_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            ("validate", Some("OrderService")),
            ("persist", Some("Repo")),
            ("log", Some("AuditService")),
        ] {
            assert!(kt_calls.contains(&expected), "kotlin {kt_calls:?}");
        }

        let swift = concat!(
            "class OrderService {\n",
            "  let repo: Repo\n",
            "  func save() {\n",
            "    self.validate()\n",
            "    self.repo.persist()\n",
            "    let svc = AuditService()\n",
            "    svc.log()\n",
            "  }\n",
            "}\n",
        );
        let sw_facts = parsers.parse(Grammar::Swift, swift).unwrap();
        let sw_calls: Vec<(&str, Option<&str>)> = sw_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            ("validate", Some("OrderService")),
            ("persist", Some("Repo")),
            ("log", Some("AuditService")),
        ] {
            assert!(sw_calls.contains(&expected), "swift {sw_calls:?}");
        }

        let rb = concat!(
            "require_relative './helper'\n",
            "class OrderService\n",
            "  def save\n",
            "    self.validate\n",
            "    svc = AuditService.new\n",
            "    svc.log\n",
            "  end\n",
            "end\n",
        );
        let rb_facts = parsers.parse(Grammar::Ruby, rb).unwrap();
        assert_eq!(rb_facts.imports.len(), 1);
        assert_eq!(rb_facts.imports[0].path, "./helper");
        assert!(rb_facts.imports[0].wildcard);
        let rb_calls: Vec<(&str, Option<&str>)> = rb_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        assert!(
            rb_calls.contains(&("validate", Some("OrderService"))),
            "{rb_calls:?}"
        );
        assert!(
            rb_calls.contains(&("log", Some("AuditService"))),
            "{rb_calls:?}"
        );
    }

    #[cfg(all(feature = "lang-core", feature = "lang-jvm", feature = "lang-dotnet"))]
    #[test]
    fn multi_framework_http_routes_prefixes_and_client_urls() {
        let mut parsers = Parsers::default();

        // Python FastAPI + Flask prefixes and methods.
        let py = concat!(
            "router = APIRouter(prefix=\"/api\")\n",
            "@router.get(\"/orders/{order_id}\")\n",
            "def get_order(order_id): pass\n",
            "@router.post(\"/orders\")\n",
            "def create_order(): pass\n",
            "bp = Blueprint('items', __name__, url_prefix='/v2')\n",
            "@bp.route('/items/<int:id>', methods=['DELETE'])\n",
            "def delete_item(id): pass\n",
        );
        let py_facts = parsers.parse(Grammar::Python, py).unwrap();
        let py_routes: Vec<_> = py_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    py_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            py_routes,
            vec![
                (Some(HttpMethod::Get), "/api/orders/:param", "get_order"),
                (Some(HttpMethod::Post), "/api/orders", "create_order"),
                (Some(HttpMethod::Delete), "/v2/items/:param", "delete_item"),
            ]
        );

        // JS/TS: Express + NestJS + fetch/axios templates.
        let ts = concat!(
            "function listOrders() {}\n",
            "function createOrder() {}\n",
            "const router = express.Router();\n",
            "router.get('/orders/:id', listOrders);\n",
            "router.post('/orders', createOrder);\n",
            "app.use('/api', router);\n",
            "@Controller('/api/billing')\n",
            "export class BillingController {\n",
            "  @Get(':id')\n",
            "  show() {}\n",
            "}\n",
            "export async function client(id: string, opts: any) {\n",
            "  await fetch(`/api/orders/${id}?expand=1#top`);\n",
            "  await fetch('/api/orders', { method: 'POST' });\n",
            "  await fetch('/api/orders', opts);\n",
            "  await axios.delete('/v2/items/' + id);\n",
            "}\n",
        );
        let ts_facts = parsers.parse(Grammar::TypeScript, ts).unwrap();
        let ts_routes: Vec<_> = ts_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    ts_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            ts_routes,
            vec![
                (Some(HttpMethod::Get), "/api/orders/:param", "listOrders"),
                (Some(HttpMethod::Post), "/api/orders", "createOrder"),
                (Some(HttpMethod::Get), "/api/billing/:param", "show"),
            ]
        );
        let client_refs: Vec<_> = ts_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Route)
            .map(|r| (r.qualifier.as_deref(), r.name.as_str()))
            .collect();
        assert_eq!(
            client_refs,
            vec![
                (Some("GET"), "/api/orders/:param"),
                (Some("POST"), "/api/orders"),
                (None, "/api/orders"),
                (Some("DELETE"), "/v2/items/:param"),
            ]
        );
        assert_eq!(
            nextjs_route_path("src/app/(admin)/api/orders/[id]/route.ts").as_deref(),
            Some("/api/orders/:param")
        );

        // Go: http.HandleFunc + Gin Group.
        let go = concat!(
            "package api\n",
            "func health() {}\n",
            "func getOrder() {}\n",
            "func register(r *Router) {\n",
            "\thttp.HandleFunc(\"/health\", health)\n",
            "\tapi := r.Group(\"/api\")\n",
            "\tapi.GET(\"/orders/:id\", getOrder)\n",
            "}\n",
        );
        let go_facts = parsers.parse(Grammar::Go, go).unwrap();
        let go_routes: Vec<_> = go_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    go_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            go_routes,
            vec![
                (None, "/health", "health"),
                (Some(HttpMethod::Get), "/api/orders/:param", "getOrder"),
            ]
        );

        // Java Spring & C# ASP.NET.
        let java = concat!(
            "@RequestMapping(\"/api/orders\")\n",
            "class OrdersController {\n",
            "  @GetMapping(\"/{id}\")\n",
            "  void get() {}\n",
            "  @PostMapping\n",
            "  void create() {}\n",
            "}\n",
        );
        let java_facts = parsers.parse(Grammar::Java, java).unwrap();
        let java_routes: Vec<_> = java_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    java_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            java_routes,
            vec![
                (Some(HttpMethod::Get), "/api/orders/:param", "get"),
                (Some(HttpMethod::Post), "/api/orders", "create"),
            ]
        );

        let cs = concat!(
            "[Route(\"api/[controller]\")]\n",
            "public class OrdersController {\n",
            "  [HttpGet(\"{id}\")]\n",
            "  public void Get() {}\n",
            "  [HttpPost]\n",
            "  public void Create() {}\n",
            "}\n",
        );
        let cs_facts = parsers.parse(Grammar::CSharp, cs).unwrap();
        let cs_routes: Vec<_> = cs_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    cs_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            cs_routes,
            vec![
                (Some(HttpMethod::Get), "/api/orders/:param", "Get"),
                (Some(HttpMethod::Post), "/api/orders", "Create"),
            ]
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn typescript_receiver_chains_optional_assertions_and_collections() {
        let mut parsers = Parsers::default();
        let ts = concat!(
            "class Client { send() {} }\n", // 1
            "class OrderRepo { getClient(): Client { return new Client(); } save() {} }\n", // 2
            "class Order { total() {} valid() { return true; } save() {} matches() { return true; } }\n", // 3
            "class CustomOrder { total() {} }\n",    // 4
            "class OtherService { create() {} }\n",  // 5
            "class OrderService {\n",                // 6
            "  private readonly repo: OrderRepo;\n", // 7
            "  constructor(repo: OrderRepo) { this.repo = repo; }\n", // 8
            "  create() {}\n",                       // 9
            "  run() {}\n",                          // 10
            "  getRepo(): OrderRepo { return this.repo; }\n", // 11
            "  get primaryRepo(): OrderRepo { return this.repo; }\n", // 12
            "  saveViaThis() {\n",                   // 13
            "    this.repo?.save();\n",              // 14
            "    this.getRepo().save();\n",          // 15
            "    this.primaryRepo.save();\n",        // 16
            "  }\n",                                 // 17
            "}\n",                                   // 18
            "function getSyncService(): OrderService { return new OrderService(new OrderRepo()); }\n", // 19
            "async function getOrderService(): Promise<OrderService> { return getSyncService(); }\n", // 20
            "async function fetchService(): Promise<OrderService | null> { return getSyncService(); }\n", // 21
            "const makeReadonly = (): Readonly<OrderService> => getSyncService();\n", // 22
            "function makePartial(): Partial<OrderService> { return getSyncService(); }\n", // 23
            "function makeNonNull(): NonNullable<OrderService | undefined> { return getSyncService(); }\n", // 24
            "function makeAmbiguous(): OrderService | OtherService { return getSyncService(); }\n", // 25
            "async function fetchOrders(): Promise<Order[]> { return []; }\n", // 26
            "async function exercise(\n",                                      // 27
            "  service: OrderService | null,\n",                               // 28
            "  raw: unknown,\n",                                               // 29
            "  ordersArr: Order[],\n",                                         // 30
            "  ordersGeneric: Array<Order>,\n",                                // 31
            "  ordersReadonly: ReadonlyArray<Order>,\n",                       // 32
            "  ordersSet: Set<Order>,\n",                                      // 33
            "  readonlyBracket: readonly Order[],\n",                          // 34
            ") {\n",                                                           // 35
            "  service?.create();\n",                                          // 36
            "  (service)!.create();\n",                                        // 37
            "  (await fetchService()).run();\n",                               // 38
            "  await getOrderService().create();\n",                           // 39
            "  (raw as OrderService).create();\n",                             // 40
            "  (<OrderService>raw).create();\n",                               // 41
            "  (raw satisfies OrderService).create();\n",                      // 42
            "  const svcAs = raw as OrderService;\n",                          // 43
            "  svcAs.create();\n",                                             // 44
            "  const svcSat = raw satisfies OrderService;\n",                  // 45
            "  svcSat.create();\n",                                            // 46
            "  const lit = raw as const;\n",                                   // 47
            "  lit.create();\n",                                               // 48
            "  makeReadonly().create();\n",                                    // 49
            "  makePartial().create();\n",                                     // 50
            "  makeNonNull().create();\n",                                     // 51
            "  makeAmbiguous().create();\n",                                   // 52
            "  service?.getRepo().save();\n",                                  // 53
            "  service!.repo.save();\n",                                       // 54
            "  getSyncService().getRepo().getClient().send();\n",              // 55
            "  for (const o of ordersArr) { o.total(); }\n",                   // 56
            "  for (const o of ordersGeneric) { o.total(); }\n",               // 57
            "  for (const o of ordersReadonly) { o.total(); }\n",              // 58
            "  for (const o of ordersSet) { o.total(); }\n",                   // 59
            "  for (const o of readonlyBracket) { o.total(); }\n",             // 60
            "  for (const o of await fetchOrders()) { o.total(); }\n",         // 61
            "  for (const k in ordersArr) { (k as any).total(); k.total(); }\n", // 62
            "  ordersArr.map((o) => o.total());\n",                            // 63
            "  ordersArr.filter(o => o.valid()).map(o => o.total());\n",       // 64
            "  ordersArr.forEach(o => o.save());\n",                           // 65
            "  const found = ordersArr.find(o => o.matches());\n",             // 66
            "  found?.total();\n",                                             // 67
            "  ordersArr.map((o: CustomOrder) => o.total());\n",               // 68
            "  ordersArr.map((o, idx) => idx.total());\n",                     // 69
            "  ordersSet.forEach(o => o.save());\n",                           // 70
            "  ordersArr.forEach(function (o) { o.save(); });\n",              // 71
            "  const localMaker = (): OrderService => getSyncService();\n",    // 72
            "  localMaker().create();\n",                                      // 73
            "  const awaited = await fetchService();\n",                       // 74
            "  awaited.run();\n",                                              // 75
            "}\n",                                                             // 76
            "function shadowed(getSyncService: any) { getSyncService().create(); }\n", // 77
            "interface IService { getRepo(): OrderRepo; repo: OrderRepo; }\n", // 78
            "function useIface(svc: IService) { svc.getRepo().save(); svc.repo.save(); }\n", // 79
        );
        let facts = parsers.parse(Grammar::TypeScript, ts).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (14, "save", Some("OrderRepo")),
            (15, "getRepo", Some("OrderService")),
            (15, "save", Some("OrderRepo")),
            (16, "save", Some("OrderRepo")),
            (36, "create", Some("OrderService")),
            (37, "create", Some("OrderService")),
            (38, "run", Some("OrderService")),
            (39, "create", Some("OrderService")),
            (40, "create", Some("OrderService")),
            (41, "create", Some("OrderService")),
            (42, "create", Some("OrderService")),
            (44, "create", Some("OrderService")),
            (46, "create", Some("OrderService")),
            (48, "create", None),
            (49, "create", Some("OrderService")),
            (50, "create", Some("OrderService")),
            (51, "create", Some("OrderService")),
            (52, "create", None),
            (53, "getRepo", Some("OrderService")),
            (53, "save", Some("OrderRepo")),
            (54, "save", Some("OrderRepo")),
            (55, "getRepo", Some("OrderService")),
            (55, "getClient", Some("OrderRepo")),
            (55, "send", Some("Client")),
            (56, "total", Some("Order")),
            (57, "total", Some("Order")),
            (58, "total", Some("Order")),
            (59, "total", Some("Order")),
            (60, "total", Some("Order")),
            (61, "total", Some("Order")),
            (62, "total", None),
            (63, "map", None),
            (63, "total", Some("Order")),
            (64, "valid", Some("Order")),
            (64, "total", Some("Order")),
            (65, "save", Some("Order")),
            (66, "matches", Some("Order")),
            (67, "total", Some("Order")),
            (68, "total", Some("CustomOrder")),
            (69, "total", None),
            (70, "save", Some("Order")),
            (71, "save", Some("Order")),
            (73, "create", Some("OrderService")),
            (75, "run", Some("OrderService")),
            (77, "create", None),
            (79, "getRepo", Some("IService")),
            (79, "save", Some("OrderRepo")),
        ] {
            assert!(
                calls.contains(&expected),
                "ts missing {expected:?} in {calls:?}"
            );
        }
        // Line 62 (`for..in` string key) and line 69 (`idx` parameter) must never guess `Order`.
        assert!(
            !calls
                .iter()
                .any(|&(line, _, q)| matches!(line, 48 | 52 | 62 | 69 | 77) && q.is_some()),
            "unexpected qualifier on soundness line in {calls:?}"
        );
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn python_receiver_cls_super_with_loops_optionals_and_chains() {
        let mut parsers = Parsers::default();
        let py = concat!(
            "from contextlib import contextmanager\n", // 1
            "from typing import ContextManager, Generator, Iterable, Iterator, List, Optional, Sequence, Set, Union\n", // 2
            "class Base:\n",                                                 // 3
            "    def run(self): pass\n",                                     // 4
            "class Mixin:\n",                                                // 5
            "    def run(self): pass\n",                                     // 6
            "class Child(Base):\n",                                          // 7
            "    def run(self):\n",                                          // 8
            "        super().run()\n",                                       // 9
            "class Multi(Base, Mixin):\n",                                   // 10
            "    def run(self):\n",                                          // 11
            "        super().run()\n",                                       // 12
            "class Dyn(make_base()):\n",                                     // 13
            "    def run(self):\n",                                          // 14
            "        super().run()\n",                                       // 15
            "class OrderRepo:\n",                                            // 16
            "    def save(self): pass\n",                                    // 17
            "class Order:\n",                                                // 18
            "    def total(self): pass\n",                                   // 19
            "class Invoice:\n",                                              // 20
            "    def total(self): pass\n",                                   // 21
            "class OrderService:\n",                                         // 22
            "    def __init__(self):\n",                                     // 23
            "        self.repo = OrderRepo()\n",                             // 24
            "    @classmethod\n",                                            // 25
            "    def from_dict(cls, raw):\n",                                // 26
            "        cls.validate()\n",                                      // 27
            "        cls().process()\n",                                     // 28
            "    def get_repo(self) -> OrderRepo:\n",                        // 29
            "        return self.repo\n",                                    // 30
            "    def process(self):\n",                                      // 31
            "        self.repo.save()\n",                                    // 32
            "        self.get_repo().save()\n",                              // 33
            "def get_service() -> OrderService:\n",                          // 34
            "    return OrderService()\n",                                   // 35
            "async def get_async_service() -> OrderService:\n",              // 36
            "    return OrderService()\n",                                   // 37
            "def open_repo_direct() -> OrderRepo:\n",                        // 38
            "    return OrderRepo()\n",                                      // 39
            "def open_repo_cm() -> ContextManager[OrderRepo]:\n",            // 40
            "    return make_cm()\n",                                        // 41
            "@contextmanager\n",                                             // 42
            "def open_repo_iter() -> Iterator[OrderRepo]:\n",                // 43
            "    yield OrderRepo()\n",                                       // 44
            "@contextmanager\n",                                             // 45
            "def open_repo_gen() -> Generator[OrderRepo, None, None]:\n",    // 46
            "    yield OrderRepo()\n",                                       // 47
            "async def exercise(\n",                                         // 48
            "    opt_a: Optional[Order],\n",                                 // 49
            "    opt_b: Order | None,\n",                                    // 50
            "    opt_c: Union[Order, None],\n",                              // 51
            "    ambig: Order | Invoice,\n",                                 // 52
            "    orders_list: list[Order],\n",                               // 53
            "    orders_typing: List[Order],\n",                             // 54
            "    orders_seq: Sequence[Order],\n",                            // 55
            "    orders_iter: Iterable[Order],\n",                           // 56
            "    orders_set: set[Order],\n",                                 // 57
            "    orders_tset: Set[Order],\n",                                // 58
            "    orders_tup: tuple[Order, ...],\n",                          // 59
            "    orders_dict: dict[str, Order],\n",                          // 60
            "):\n",                                                          // 61
            "    with OrderRepo() as r1:\n",                                 // 62
            "        r1.save()\n",                                           // 63
            "    with open_repo_direct() as r2:\n",                          // 64
            "        r2.save()\n",                                           // 65
            "    with open_repo_cm() as r3:\n",                              // 66
            "        r3.save()\n",                                           // 67
            "    with open_repo_iter() as r4:\n",                            // 68
            "        r4.save()\n",                                           // 69
            "    with open_repo_gen() as r5:\n",                             // 70
            "        r5.save()\n",                                           // 71
            "    with open('x') as f:\n",                                    // 72
            "        f.read()\n",                                            // 73
            "    opt_a.total()\n",                                           // 74
            "    opt_b.total()\n",                                           // 75
            "    opt_c.total()\n",                                           // 76
            "    ambig.total()\n",                                           // 77
            "    for o in orders_list:\n",                                   // 78
            "        o.total()\n",                                           // 79
            "    for o in orders_typing:\n",                                 // 80
            "        o.total()\n",                                           // 81
            "    for o in orders_seq:\n",                                    // 82
            "        o.total()\n",                                           // 83
            "    for o in orders_iter:\n",                                   // 84
            "        o.total()\n",                                           // 85
            "    for o in orders_set:\n",                                    // 86
            "        o.total()\n",                                           // 87
            "    for o in orders_tset:\n",                                   // 88
            "        o.total()\n",                                           // 89
            "    for o in orders_tup:\n",                                    // 90
            "        o.total()\n",                                           // 91
            "    for o in orders_dict.values():\n",                          // 92
            "        o.total()\n",                                           // 93
            "    for k, o in orders_dict.items():\n",                        // 94
            "        o.total()\n",                                           // 95
            "    get_service().process()\n",                                 // 96
            "    (await get_async_service()).process()\n",                   // 97
            "    get_service().get_repo().save()\n",                         // 98
            "    open_repo_iter().save()\n",                                 // 99
            "    orders_list.append(opt_a)\n",                               // 100
            "    opt_mod: typing.Optional[Order] = None\n",                  // 101
            "    opt_mod.total()\n",                                         // 102
            "def open_repo_abc() -> collections.abc.Iterator[OrderRepo]:\n", // 103
            "    yield OrderRepo()\n",                                       // 104
            "class Tx:\n",                                                   // 105
            "    def commit(self): pass\n",                                  // 106
            "class TxRepo:\n",                                               // 107
            "    def tx(self) -> Tx: return Tx()\n",                         // 108
            "class PropService:\n",                                          // 109
            "    @property\n",                                               // 110
            "    def repo(self) -> OrderRepo: return OrderRepo()\n",         // 111
            "async def more_py(svc: PropService):\n",                        // 112
            "    async with open_repo_abc() as r:\n",                        // 113
            "        r.save()\n",                                            // 114
            "    with TxRepo() as tr, tr.tx() as tx:\n",                     // 115
            "        tx.commit()\n",                                         // 116
            "    svc.repo.save()\n",                                         // 117
        );
        let facts = parsers.parse(Grammar::Python, py).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (9, "run", Some("Base")),
            (12, "run", None),
            (15, "run", None),
            (27, "validate", Some("OrderService")),
            (28, "process", Some("OrderService")),
            (32, "save", Some("OrderRepo")),
            (33, "get_repo", Some("OrderService")),
            (33, "save", Some("OrderRepo")),
            (63, "save", Some("OrderRepo")),
            (65, "save", Some("OrderRepo")),
            (67, "save", Some("OrderRepo")),
            (69, "save", Some("OrderRepo")),
            (71, "save", Some("OrderRepo")),
            (73, "read", None),
            (74, "total", Some("Order")),
            (75, "total", Some("Order")),
            (76, "total", Some("Order")),
            (77, "total", None),
            (79, "total", Some("Order")),
            (81, "total", Some("Order")),
            (83, "total", Some("Order")),
            (85, "total", Some("Order")),
            (87, "total", Some("Order")),
            (89, "total", Some("Order")),
            (91, "total", Some("Order")),
            (93, "total", Some("Order")),
            (95, "total", Some("Order")),
            (96, "process", Some("OrderService")),
            (97, "process", Some("OrderService")),
            (98, "get_repo", Some("OrderService")),
            (98, "save", Some("OrderRepo")),
            (99, "save", None),
            (100, "append", None),
            (102, "total", Some("Order")),
            (114, "save", Some("OrderRepo")),
            (115, "tx", Some("TxRepo")),
            (116, "commit", Some("Tx")),
            (117, "save", Some("OrderRepo")),
        ] {
            assert!(
                calls.contains(&expected),
                "py missing {expected:?} in {calls:?}"
            );
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn go_receiver_multi_return_range_chains_and_struct_embedding() {
        let mut parsers = Parsers::default();
        let go = concat!(
            "package app\n",                                                             // 1
            "type OrderID string\n",                                                     // 2
            "func (id OrderID) Label() {}\n",                                            // 3
            "type Order struct{}\n",                                                     // 4
            "func (o *Order) Total() {}\n",                                              // 5
            "type Repo struct{}\n",                                                      // 6
            "func (r *Repo) Find() {}\n",                                                // 7
            "type Store struct { repo *Repo }\n",                                        // 8
            "func (st *Store) Save() {}\n",                                              // 9
            "func (st *Store) Close() {}\n",                                             // 10
            "func (st *Store) Flush() {}\n",                                             // 11
            "func (st *Store) Repo() *Repo { return st.repo }\n",                        // 12
            "type Audit struct{}\n",                                                     // 13
            "func (a *Audit) Flush() {}\n",                                              // 14
            "type Server struct {\n",                                                    // 15
            "\t*Store\n",                                                                // 16
            "}\n",                                                                       // 17
            "func (s *Server) Close() {}\n",                                             // 18
            "func (s *Server) Store() *Store { return s.Store }\n",                      // 19
            "func (s *Server) Handle() {\n",                                             // 20
            "\ts.Save()\n",                                                              // 21
            "\ts.Close()\n",                                                             // 22
            "\ts.ExternalOtherFile()\n",                                                 // 23
            "}\n",                                                                       // 24
            "type ValServer struct { Store }\n",                                         // 25
            "type DualServer struct {\n",                                                // 26
            "\t*Store\n",                                                                // 27
            "\t*Audit\n",                                                                // 28
            "}\n",                                                                       // 29
            "func MustServer() *Server { return &Server{} }\n",                          // 30
            "func NewServer() (*Server, error) { return &Server{}, nil }\n",             // 31
            "func GetOrders() []*Order { return nil }\n",                                // 32
            "func exercise(\n",                                                          // 33
            "\tsliceOrders []Order,\n",                                                  // 34
            "\tptrOrders []*Order,\n",                                                   // 35
            "\tarrOrders [2]Order,\n",                                                   // 36
            "\tstrMap map[string]*Order,\n",                                             // 37
            "\tidMap map[OrderID]*Order,\n",                                             // 38
            ") {\n",                                                                     // 39
            "\ts1 := &Server{}\n",                                                       // 40
            "\ts1.Save()\n",                                                             // 41
            "\ts1.Close()\n",                                                            // 42
            "\ts2, err := NewServer()\n",                                                // 43
            "\ts2.Save()\n",                                                             // 44
            "\ts2.Close()\n",                                                            // 45
            "\terr.Error()\n",                                                           // 46
            "\tif s3, err := NewServer(); err == nil {\n",                               // 47
            "\t\ts3.Save()\n",                                                           // 48
            "\t}\n",                                                                     // 49
            "\tMustServer().Store().Save()\n",                                           // 50
            "\tMustServer().Store().Repo().Find()\n",                                    // 51
            "\ts1.Store().Save()\n",                                                     // 52
            "\ts1.Store.Save()\n",                                                       // 53
            "\tvs := ValServer{}\n",                                                     // 54
            "\tvs.Save()\n",                                                             // 55
            "\tds := &DualServer{}\n",                                                   // 56
            "\tds.Flush()\n",                                                            // 57
            "\tds.Save()\n",                                                             // 58
            "\tfor _, o := range sliceOrders { o.Total() }\n",                           // 59
            "\tfor _, o := range ptrOrders { o.Total() }\n",                             // 60
            "\tfor _, o := range arrOrders { o.Total() }\n",                             // 61
            "\tfor _, o := range strMap { o.Total() }\n",                                // 62
            "\tfor k := range idMap { k.Label() }\n",                                    // 63
            "\tfor k, o := range idMap { k.Label(); o.Total() }\n",                      // 64
            "\tfor i := range ptrOrders { i.Total() }\n",                                // 65
            "\tfor _, o := range GetOrders() { o.Total() }\n",                           // 66
            "\tvar sVal Server\n",                                                       // 67
            "\tsVal.Save()\n",                                                           // 68
            "\tvar sPtr *Server\n",                                                      // 69
            "\tsPtr.Repo().Find()\n",                                                    // 70
            "\tsPtr.repo.Find()\n",                                                      // 71
            "\tsNew := new(Server)\n",                                                   // 72
            "\tsNew.Save()\n",                                                           // 73
            "\tvar sVar, _ = NewServer()\n",                                             // 74
            "\tsVar.Save()\n",                                                           // 75
            "\toFound, ok := strMap[\"k\"]\n",                                           // 76
            "\tif ok { oFound.Total() }\n",                                              // 77
            "}\n",                                                                       // 78
            "type Mid struct { *Store }\n",                                              // 79
            "type DeepServer struct { *Mid }\n",                                         // 80
            "type ExtServer struct { *ext.Store }\n",                                    // 81
            "func NewNamedServer() (srv *Server, ok bool) { return &Server{}, true }\n", // 82
            "func moreGo(raw any) {\n",                                                  // 83
            "\tdeep := &DeepServer{}\n",                                                 // 84
            "\tdeep.Save()\n",                                                           // 85
            "\tes := &ExtServer{}\n",                                                    // 86
            "\tes.Save()\n",                                                             // 87
            "\tnamed, ok := NewNamedServer()\n",                                         // 88
            "\tif ok { named.Save() }\n",                                                // 89
            "\tif cast, ok := raw.(*Server); ok { cast.Save() }\n",                      // 90
            "}\n",                                                                       // 91
        );
        let facts = parsers.parse(Grammar::Go, go).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (21, "Save", Some("Store")),
            (22, "Close", Some("Server")),
            (23, "ExternalOtherFile", Some("Server")),
            (41, "Save", Some("Store")),
            (42, "Close", Some("Server")),
            (44, "Save", Some("Store")),
            (45, "Close", Some("Server")),
            (46, "Error", None),
            (48, "Save", Some("Store")),
            (50, "Store", Some("Server")),
            (50, "Save", Some("Store")),
            (51, "Store", Some("Server")),
            (51, "Repo", Some("Store")),
            (51, "Find", Some("Repo")),
            (52, "Store", Some("Server")),
            (52, "Save", Some("Store")),
            (53, "Save", Some("Store")),
            (55, "Save", Some("Store")),
            (57, "Flush", Some("DualServer")),
            (58, "Save", Some("Store")),
            (59, "Total", Some("Order")),
            (60, "Total", Some("Order")),
            (61, "Total", Some("Order")),
            (62, "Total", Some("Order")),
            (63, "Label", Some("OrderID")),
            (64, "Label", Some("OrderID")),
            (64, "Total", Some("Order")),
            (65, "Total", None),
            (66, "Total", Some("Order")),
            (68, "Save", Some("Store")),
            (70, "Repo", Some("Store")),
            (70, "Find", Some("Repo")),
            (71, "Find", Some("Repo")),
            (73, "Save", Some("Store")),
            (75, "Save", Some("Store")),
            (77, "Total", Some("Order")),
            (85, "Save", Some("Store")),
            (87, "Save", Some("ExtServer")),
            (89, "Save", Some("Store")),
            (90, "Save", Some("Store")),
        ] {
            assert!(
                calls.contains(&expected),
                "go missing {expected:?} in {calls:?}"
            );
        }
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn polyglot_receiver_inference_handles_malformed_and_cyclic_inputs_without_panic() {
        let mut parsers = Parsers::default();
        let _ = parsers.parse(
            Grammar::TypeScript,
            "const a = b; const b = a; (a as ).foo(); (<>a).bar(); a?.?.baz(); for (const x of x) { x.run(); }",
        );
        let _ = parsers.parse(
            Grammar::Python,
            "class A(B, *c):\n    def f(self): super().x()\nwith () as :\n    pass\nfor x in x:\n    x.y()\n",
        );
        let _ = parsers.parse(
            Grammar::Go,
            "package p\ntype A struct { *B }\ntype B struct { *A }\nfunc f() { var a *A; a.Missing(); for _, x := range x { x.Go() } }\n",
        );
    }

    #[cfg(feature = "lang-jvm")]
    #[test]
    fn java_receiver_chains_casts_wrappers_streams_and_super() {
        let mut parsers = Parsers::default();
        let java = concat!(
            "class Client { void send() {} }\n", // 1
            "class OrderRepo { Client client; Client getClient() { return client; } void save() {} }\n", // 2
            "class Order { void total() {} boolean isValid() { return true; } void save() {} }\n", // 3
            "class OtherOrder { void total() {} }\n", // 4
            "class BaseService {\n",                  // 5
            "  OrderRepo baseRepo;\n",                // 6
            "  void baseRun() {}\n",                  // 7
            "}\n",                                    // 8
            "record OrderBox(OrderRepo repo) { void flush() { this.repo.save(); } }\n", // 9
            "class OrderService extends BaseService {\n", // 10
            "  private final OrderRepo repo;\n",      // 11
            "  OrderRepo getRepo() { return repo; }\n", // 12
            "  OrderService getService() { return this; }\n", // 13
            "  Order ambiguous(int x) { return null; }\n", // 14
            "  OtherOrder ambiguous(String s) { return null; }\n", // 15
            "  void create() {}\n",                   // 16
            "  void demo(\n",                         // 17
            "    Object obj,\n",                      // 18
            "    Optional<Order> opt,\n",             // 19
            "    CompletableFuture<Order> fut,\n",    // 20
            "    List<Order> listOrders,\n",          // 21
            "    Set<Order> setOrders,\n",            // 22
            "    Collection<Order> collOrders,\n",    // 23
            "    Iterable<Order> iterOrders,\n",      // 24
            "    Order[] arrOrders\n",                // 25
            "  ) {\n",                                // 26
            "    OrderService svc = new OrderService();\n", // 27
            "    svc.create();\n",                    // 28
            "    var inferred = new OrderService();\n", // 29
            "    inferred.create();\n",               // 30
            "    this.repo.save();\n",                // 31
            "    repo.save();\n",                     // 32
            "    new OrderService().create();\n",     // 33
            "    ((OrderService) obj).create();\n",   // 34
            "    var castSvc = (OrderService) obj;\n", // 35
            "    castSvc.create();\n",                // 36
            "    opt.get().total();\n",               // 37
            "    opt.orElseThrow().total();\n",       // 38
            "    opt.orElse(null).total();\n",        // 39
            "    opt.ifPresent(o -> o.save());\n",    // 40
            "    fut.join().total();\n",              // 41
            "    fut.get().total();\n",               // 42
            "    fut.thenAccept(o -> o.save());\n",   // 43
            "    for (Order o : listOrders) { o.total(); }\n", // 44
            "    for (var o : setOrders) { o.total(); }\n", // 45
            "    for (var o : collOrders) { o.total(); }\n", // 46
            "    for (var o : iterOrders) { o.total(); }\n", // 47
            "    for (var o : arrOrders) { o.total(); }\n", // 48
            "    listOrders.stream().filter(o -> o.isValid()).map(o -> o.total());\n", // 49
            "    listOrders.forEach(o -> o.save());\n", // 50
            "    listOrders.forEach((o) -> o.save());\n", // 51
            "    listOrders.stream().findFirst().orElseThrow().total();\n", // 52
            "    arrOrders[0].total();\n",            // 53
            "    getService().getRepo().save();\n",   // 54
            "    getService().getRepo().getClient().send();\n", // 55
            "    this.getRepo().save();\n",           // 56
            "    this.baseRepo.save();\n",            // 57
            "    super.baseRun();\n",                 // 58
            "    ambiguous(1).total();\n",            // 59
            "    obj.create();\n",                    // 60
            "    listOrders.stream().map(o -> o.total()).forEach(x -> x.save());\n", // 61
            "  }\n",                                  // 62
            "}\n",                                    // 63
        );
        let facts = parsers.parse(Grammar::Java, java).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (9, "save", Some("OrderRepo")),
            (28, "create", Some("OrderService")),
            (30, "create", Some("OrderService")),
            (31, "save", Some("OrderRepo")),
            (32, "save", Some("OrderRepo")),
            (33, "create", Some("OrderService")),
            (34, "create", Some("OrderService")),
            (36, "create", Some("OrderService")),
            (37, "total", Some("Order")),
            (38, "total", Some("Order")),
            (39, "total", Some("Order")),
            (40, "save", Some("Order")),
            (41, "total", Some("Order")),
            (42, "total", Some("Order")),
            (43, "save", Some("Order")),
            (44, "total", Some("Order")),
            (45, "total", Some("Order")),
            (46, "total", Some("Order")),
            (47, "total", Some("Order")),
            (48, "total", Some("Order")),
            (49, "isValid", Some("Order")),
            (49, "total", Some("Order")),
            (50, "save", Some("Order")),
            (51, "save", Some("Order")),
            (52, "total", Some("Order")),
            (53, "total", Some("Order")),
            (54, "getRepo", Some("OrderService")),
            (54, "save", Some("OrderRepo")),
            (55, "getRepo", Some("OrderService")),
            (55, "getClient", Some("OrderRepo")),
            (55, "send", Some("Client")),
            (56, "getRepo", Some("OrderService")),
            (56, "save", Some("OrderRepo")),
            (57, "save", Some("OrderRepo")),
            (58, "baseRun", Some("BaseService")),
            (59, "total", None),
            (60, "create", None),
            (61, "total", Some("Order")),
            (61, "save", None),
        ] {
            assert!(
                calls.contains(&expected),
                "java missing {expected:?} in {calls:?}"
            );
        }
        assert!(
            !calls
                .iter()
                .any(|&(line, name, q)| ((line == 59 || line == 60)
                    || (line == 61 && name == "save"))
                    && q.is_some()),
            "unexpected java qualifier on soundness line in {calls:?}"
        );
    }

    #[cfg(feature = "lang-jvm")]
    #[test]
    fn kotlin_receiver_chains_safe_calls_casts_collections_scope_fns_and_super() {
        let mut parsers = Parsers::default();
        let kt = concat!(
            "interface Iface { fun ping() }\n",                   // 1
            "open class BaseService { open fun baseRun() {} }\n", // 2
            "class Client { fun send() {} }\n",                   // 3
            "class OrderRepo { val client: Client = Client(); fun save() {} }\n", // 4
            "class Order { fun total() {} fun isValid(): Boolean = true; fun save() {} }\n", // 5
            "fun getService(): OrderService = OrderService(OrderRepo())\n", // 6
            "class OrderService(private val repo: OrderRepo) : Iface, BaseService() {\n", // 7
            "  fun getRepo(): OrderRepo = repo\n",                // 8
            "  fun create() {}\n",                                // 9
            "  fun log() {}\n",                                   // 10
            "  fun demo(\n",                                      // 11
            "    raw: Any?,\n",                                   // 12
            "    opt: OrderService?,\n",                          // 13
            "    listOrders: List<Order>,\n",                     // 14
            "    mutOrders: MutableList<Order>,\n",               // 15
            "    setOrders: Set<Order>,\n",                       // 16
            "    seqOrders: Sequence<Order>,\n",                  // 17
            "    arrOrders: Array<Order>\n",                      // 18
            "  ) {\n",                                            // 19
            "    val svc: OrderService = OrderService(repo)\n",   // 20
            "    val ctor = OrderService(repo)\n",                // 21
            "    svc.create()\n",                                 // 22
            "    ctor.create()\n",                                // 23
            "    opt?.create()\n",                                // 24
            "    opt!!.create()\n",                               // 25
            "    (raw as OrderService).create()\n",               // 26
            "    (raw as? OrderService)?.create()\n",             // 27
            "    val castVal = raw as OrderService\n",            // 28
            "    castVal.create()\n",                             // 29
            "    for (o in listOrders) { o.total() }\n",          // 30
            "    for (o in mutOrders) { o.total() }\n",           // 31
            "    for (o in setOrders) { o.total() }\n",           // 32
            "    for (o in seqOrders) { o.total() }\n",           // 33
            "    for (o in arrOrders) { o.total() }\n",           // 34
            "    listOrders.map { it.total() }\n",                // 35
            "    listOrders.forEach { it.save() }\n",             // 36
            "    listOrders.filter { it.isValid() }.map { o -> o.total() }\n", // 37
            "    listOrders.map({ it.total() })\n",               // 38
            "    svc.let { it.create() }\n",                      // 39
            "    opt?.let { it.create() }\n",                     // 40
            "    svc.also { it.log() }.create()\n",               // 41
            "    svc.let { s -> s.create() }\n",                  // 42
            "    svc.apply { this.create() }\n",                  // 43
            "    getService().getRepo().save()\n",                // 44
            "    getService().getRepo().client.send()\n",         // 45
            "    this.repo.save()\n",                             // 46
            "    super.baseRun()\n",                              // 47
            "    raw.create()\n",                                 // 48
            "    listOrders.map { o -> it.total() }\n",           // 49
            "  }\n",                                              // 50
            "}\n",                                                // 51
            "class AmbigMulti : Iface, OtherIface { fun f() { super.ping() } }\n", // 52
        );
        let facts = parsers.parse(Grammar::Kotlin, kt).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (22, "create", Some("OrderService")),
            (23, "create", Some("OrderService")),
            (24, "create", Some("OrderService")),
            (25, "create", Some("OrderService")),
            (26, "create", Some("OrderService")),
            (27, "create", Some("OrderService")),
            (29, "create", Some("OrderService")),
            (30, "total", Some("Order")),
            (31, "total", Some("Order")),
            (32, "total", Some("Order")),
            (33, "total", Some("Order")),
            (34, "total", Some("Order")),
            (35, "total", Some("Order")),
            (36, "save", Some("Order")),
            (37, "isValid", Some("Order")),
            (37, "total", Some("Order")),
            (38, "total", Some("Order")),
            (39, "create", Some("OrderService")),
            (40, "create", Some("OrderService")),
            (41, "log", Some("OrderService")),
            (41, "create", Some("OrderService")),
            (42, "create", Some("OrderService")),
            (43, "create", Some("OrderService")),
            (44, "getRepo", Some("OrderService")),
            (44, "save", Some("OrderRepo")),
            (45, "getRepo", Some("OrderService")),
            (45, "send", Some("Client")),
            (46, "save", Some("OrderRepo")),
            (47, "baseRun", Some("BaseService")),
            (48, "create", None),
            (49, "total", None),
            (52, "ping", None),
        ] {
            assert!(
                calls.contains(&expected),
                "kotlin missing {expected:?} in {calls:?}"
            );
        }
        assert!(
            !calls
                .iter()
                .any(|&(line, _, q)| matches!(line, 48 | 49 | 52) && q.is_some()),
            "unexpected kotlin qualifier on soundness line in {calls:?}"
        );
    }

    #[cfg(feature = "lang-dotnet")]
    #[test]
    fn csharp_receiver_chains_await_nullables_casts_linq_and_base() {
        let mut parsers = Parsers::default();
        let cs = concat!(
            "interface IService { void Ping(); }\n", // 1
            "class BaseService { public virtual void BaseRun() {} }\n", // 2
            "class Client { public void Send() {} }\n", // 3
            "class OrderRepo { public Client Client { get; } public void Save() {} }\n", // 4
            "class Order { public void Total() {} public bool IsValid() => true; }\n", // 5
            "class OrderService : BaseService, IService {\n", // 6
            "  private readonly OrderRepo repo;\n",  // 7
            "  public OrderRepo Repo { get; }\n",    // 8
            "  public OrderRepo GetRepo() => repo;\n", // 9
            "  public OrderService GetService() => this;\n", // 10
            "  public Task<OrderService> GetServiceAsync() => Task.FromResult(this);\n", // 11
            "  public void Create() {}\n",           // 12
            "  public async Task Demo(\n",           // 13
            "    object obj,\n",                     // 14
            "    OrderService? opt,\n",              // 15
            "    Task<Order> orderTask,\n",          // 16
            "    ValueTask<Order> orderVt,\n",       // 17
            "    Nullable<Order> nullOrder,\n",      // 18
            "    List<Order> listOrders,\n",         // 19
            "    IList<Order> ilistOrders,\n",       // 20
            "    IEnumerable<Order> enumOrders,\n",  // 21
            "    IReadOnlyList<Order> roOrders,\n",  // 22
            "    Order[] arrOrders\n",               // 23
            "  ) {\n",                               // 24
            "    OrderService svc = new OrderService();\n", // 25
            "    var inferred = new OrderService();\n", // 26
            "    OrderService targetNew = new();\n", // 27
            "    svc.Create();\n",                   // 28
            "    inferred.Create();\n",              // 29
            "    targetNew.Create();\n",             // 30
            "    opt?.Create();\n",                  // 31
            "    opt!.Create();\n",                  // 32
            "    ((OrderService)obj).Create();\n",   // 33
            "    (obj as OrderService)?.Create();\n", // 34
            "    if (obj is OrderService patSvc) { patSvc.Create(); }\n", // 35
            "    await GetServiceAsync().Create();\n", // 36
            "    (await GetServiceAsync()).Create();\n", // 37
            "    var o1 = await orderTask;\n",       // 38
            "    o1.Total();\n",                     // 39
            "    (await orderVt).Total();\n",        // 40
            "    nullOrder.Value.Total();\n",        // 41
            "    nullOrder?.Total();\n",             // 42
            "    foreach (var o in listOrders) { o.Total(); }\n", // 43
            "    foreach (Order o in arrOrders) { o.Total(); }\n", // 44
            "    foreach (var o in ilistOrders) { o.Total(); }\n", // 45
            "    foreach (var o in enumOrders) { o.Total(); }\n", // 46
            "    foreach (var o in roOrders) { o.Total(); }\n", // 47
            "    listOrders.Where(o => o.IsValid()).Select(o => o.Total());\n", // 48
            "    roOrders.First().Total();\n",       // 49
            "    GetService().Repo.Save();\n",       // 50
            "    GetService().GetRepo().Client.Send();\n", // 51
            "    opt?.Repo?.Save();\n",              // 52
            "    this.repo.Save();\n",               // 53
            "    this.Create();\n",                  // 54
            "    base.BaseRun();\n",                 // 55
            "    await GetServiceAsync().ConfigureAwait(false);\n", // 56
            "    obj.Unknown.Create();\n",           // 57
            "  }\n",                                 // 58
            "}\n",                                   // 59
            "class OnlyIface : IService { public void Ping() { base.Ping(); } }\n", // 60
        );
        let facts = parsers.parse(Grammar::CSharp, cs).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (28, "Create", Some("OrderService")),
            (29, "Create", Some("OrderService")),
            (30, "Create", Some("OrderService")),
            (31, "Create", Some("OrderService")),
            (32, "Create", Some("OrderService")),
            (33, "Create", Some("OrderService")),
            (34, "Create", Some("OrderService")),
            (35, "Create", Some("OrderService")),
            (36, "Create", Some("OrderService")),
            (37, "Create", Some("OrderService")),
            (39, "Total", Some("Order")),
            (40, "Total", Some("Order")),
            (41, "Total", Some("Order")),
            (42, "Total", Some("Order")),
            (43, "Total", Some("Order")),
            (44, "Total", Some("Order")),
            (45, "Total", Some("Order")),
            (46, "Total", Some("Order")),
            (47, "Total", Some("Order")),
            (48, "IsValid", Some("Order")),
            (48, "Total", Some("Order")),
            (49, "Total", Some("Order")),
            (50, "Save", Some("OrderRepo")),
            (51, "GetRepo", Some("OrderService")),
            (51, "Send", Some("Client")),
            (52, "Save", Some("OrderRepo")),
            (53, "Save", Some("OrderRepo")),
            (54, "Create", Some("OrderService")),
            (55, "BaseRun", Some("BaseService")),
            (56, "ConfigureAwait", None),
            (57, "Create", None),
            (60, "Ping", None),
        ] {
            assert!(
                calls.contains(&expected),
                "csharp missing {expected:?} in {calls:?}"
            );
        }
        assert!(
            !calls
                .iter()
                .any(|&(line, _, q)| matches!(line, 56 | 57 | 60) && q.is_some()),
            "unexpected csharp qualifier on soundness line in {calls:?}"
        );
    }

    #[cfg(feature = "lang-apple")]
    #[test]
    fn swift_receiver_chains_optionals_if_guard_let_async_collections_and_super() {
        let mut parsers = Parsers::default();
        let swift = concat!(
            "protocol Proto { func ping() }\n",          // 1
            "class BaseService { func baseRun() {} }\n", // 2
            "class Client { func send() {} }\n",         // 3
            "class OrderRepo { let client: Client = Client(); func save() {} }\n", // 4
            "class Order { func total() {} func isValid() -> Bool { true } func save() {} }\n", // 5
            "func getService() -> OrderService { OrderService() }\n", // 6
            "func fetchService() async throws -> OrderService { OrderService() }\n", // 7
            "class OrderService: BaseService, Proto {\n", // 8
            "  let repo: OrderRepo = OrderRepo()\n",     // 9
            "  func getRepo() -> OrderRepo { return repo }\n", // 10
            "  func create() {}\n",                      // 11
            "  func run() {}\n",                         // 12
            "  func demo(\n",                            // 13
            "    raw: Any,\n",                           // 14
            "    optSvc: OrderService?,\n",              // 15
            "    ordersBracket: [Order],\n",             // 16
            "    ordersArray: Array<Order>,\n",          // 17
            "    ordersSet: Set<Order>\n",               // 18
            "  ) async throws {\n",                      // 19
            "    let svc: OrderService = OrderService()\n", // 20
            "    let ctor = OrderService()\n",           // 21
            "    svc.create()\n",                        // 22
            "    ctor.create()\n",                       // 23
            "    optSvc?.create()\n",                    // 24
            "    optSvc!.create()\n",                    // 25
            "    if let s = optSvc { s.create() } else { s.create() }\n", // 26
            "    if let optSvc { optSvc.create() }\n",   // 27
            "    if let s = optSvc, let r = s.repo { s.create(); r.save() }\n", // 28
            "    guard let g = optSvc else { g.create(); return }\n", // 29
            "    g.create()\n",                          // 30
            "    try await fetchService().run()\n",      // 31
            "    (try await fetchService()).run()\n",    // 32
            "    (raw as? OrderService)?.create()\n",    // 33
            "    (raw as! OrderService).create()\n",     // 34
            "    let castSvc = raw as? OrderService\n",  // 35
            "    castSvc?.create()\n",                   // 36
            "    for order in ordersBracket { order.total() }\n", // 37
            "    for order in ordersArray { order.total() }\n", // 38
            "    for order in ordersSet { order.total() }\n", // 39
            "    ordersBracket.map { $0.total() }\n",    // 40
            "    ordersBracket.filter { $0.isValid() }.map { o in o.total() }\n", // 41
            "    ordersBracket.forEach({ $0.save() })\n", // 42
            "    ordersBracket.first?.total()\n",        // 43
            "    getService().repo.save()\n",            // 44
            "    getService().getRepo().client.send()\n", // 45
            "    self.repo.save()\n",                    // 46
            "    super.baseRun()\n",                     // 47
            "    ordersBracket.map { $1.total() }\n",    // 48
            "  }\n",                                     // 49
            "}\n",                                       // 50
            "extension OrderService { func ext() { self.repo.save() } }\n", // 51
            "class OnlyProto: Proto { func ping() { super.ping() } }\n", // 52
        );
        let facts = parsers.parse(Grammar::Swift, swift).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (22, "create", Some("OrderService")),
            (23, "create", Some("OrderService")),
            (24, "create", Some("OrderService")),
            (25, "create", Some("OrderService")),
            (26, "create", Some("OrderService")),
            (26, "create", None),
            (27, "create", Some("OrderService")),
            (28, "create", Some("OrderService")),
            (28, "save", Some("OrderRepo")),
            (29, "create", None),
            (30, "create", Some("OrderService")),
            (31, "run", Some("OrderService")),
            (32, "run", Some("OrderService")),
            (33, "create", Some("OrderService")),
            (34, "create", Some("OrderService")),
            (36, "create", Some("OrderService")),
            (37, "total", Some("Order")),
            (38, "total", Some("Order")),
            (39, "total", Some("Order")),
            (40, "total", Some("Order")),
            (41, "isValid", Some("Order")),
            (41, "total", Some("Order")),
            (42, "save", Some("Order")),
            (43, "total", Some("Order")),
            (44, "save", Some("OrderRepo")),
            (45, "getRepo", Some("OrderService")),
            (45, "send", Some("Client")),
            (46, "save", Some("OrderRepo")),
            (47, "baseRun", Some("BaseService")),
            (48, "total", None),
            (51, "save", Some("OrderRepo")),
            (52, "ping", None),
        ] {
            assert!(
                calls.contains(&expected),
                "swift missing {expected:?} in {calls:?}"
            );
        }
        assert!(
            !calls
                .iter()
                .any(|&(line, _, q)| matches!(line, 29 | 48 | 52) && q.is_some()),
            "unexpected swift qualifier on soundness line in {calls:?}"
        );
    }

    #[cfg(feature = "lang-web")]
    #[test]
    fn dart_receiver_chains_null_aware_casts_futures_collections_and_super() {
        let mut parsers = Parsers::default();
        let dart = concat!(
            "class BaseService { void baseRun() {} }\n", // 1
            "class Client { void send() {} }\n",         // 2
            "class OrderRepo { final Client client = Client(); void save() {} }\n", // 3
            "class Order { void total() {} bool valid() => true; void save() {} }\n", // 4
            "OrderService getService() => OrderService();\n", // 5
            "Future<OrderService> fetchService() async => OrderService();\n", // 6
            "class OrderService extends BaseService {\n", // 7
            "  final OrderRepo repo = OrderRepo();\n",   // 8
            "  OrderRepo get primaryRepo => repo;\n",    // 9
            "  OrderRepo getRepo() => repo;\n",          // 10
            "  OrderService();\n",                       // 11
            "  OrderService.named();\n",                 // 12
            "  void create() {}\n",                      // 13
            "  void run() {}\n",                         // 14
            "  Future<void> demo(\n",                    // 15
            "    Object raw,\n",                         // 16
            "    OrderService? opt,\n",                  // 17
            "    Future<OrderService> fut,\n",           // 18
            "    FutureOr<OrderService> futOr,\n",       // 19
            "    List<Order> listOrders,\n",             // 20
            "    Set<Order> setOrders,\n",               // 21
            "    Iterable<Order> iterOrders\n",          // 22
            "  ) async {\n",                             // 23
            "    final OrderService svc = OrderService();\n", // 24
            "    final inferred = OrderService();\n",    // 25
            "    var varSvc = OrderService();\n",        // 26
            "    svc.create();\n",                       // 27
            "    inferred.create();\n",                  // 28
            "    varSvc.create();\n",                    // 29
            "    opt?.create();\n",                      // 30
            "    opt!.create();\n",                      // 31
            "    (raw as OrderService).create();\n",     // 32
            "    await fetchService().run();\n",         // 33
            "    (await fetchService()).run();\n",       // 34
            "    final s1 = await fut;\n",               // 35
            "    s1.create();\n",                        // 36
            "    final s2 = await futOr;\n",             // 37
            "    s2.create();\n",                        // 38
            "    fut.then((s) => s.create());\n",        // 39
            "    for (final o in listOrders) { o.total(); }\n", // 40
            "    for (var o in setOrders) { o.total(); }\n", // 41
            "    for (final o in iterOrders) { o.total(); }\n", // 42
            "    listOrders.map((o) => o.total());\n",   // 43
            "    iterOrders.where((o) => o.valid()).map((o) => o.total());\n", // 44
            "    listOrders.first.total();\n",           // 45
            "    listOrders[0].total();\n",              // 46
            "    getService().repo.save();\n",           // 47
            "    getService().primaryRepo.save();\n",    // 48
            "    getService().getRepo().client.send();\n", // 49
            "    OrderService.named().create();\n",      // 50
            "    this.repo.save();\n",                   // 51
            "    this.getRepo().save();\n",              // 52
            "    super.baseRun();\n",                    // 53
            "    svc..create()..run();\n",               // 54
            "    raw.create();\n",                       // 55
            "  }\n",                                     // 56
            "}\n",                                       // 57
        );
        let facts = parsers.parse(Grammar::Dart, dart).unwrap();
        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (27, "create", Some("OrderService")),
            (28, "create", Some("OrderService")),
            (29, "create", Some("OrderService")),
            (30, "create", Some("OrderService")),
            (31, "create", Some("OrderService")),
            (32, "create", Some("OrderService")),
            (33, "run", Some("OrderService")),
            (34, "run", Some("OrderService")),
            (36, "create", Some("OrderService")),
            (38, "create", Some("OrderService")),
            (39, "create", Some("OrderService")),
            (40, "total", Some("Order")),
            (41, "total", Some("Order")),
            (42, "total", Some("Order")),
            (43, "total", Some("Order")),
            (44, "valid", Some("Order")),
            (44, "total", Some("Order")),
            (45, "total", Some("Order")),
            (46, "total", Some("Order")),
            (47, "save", Some("OrderRepo")),
            (48, "save", Some("OrderRepo")),
            (49, "getRepo", Some("OrderService")),
            (49, "send", Some("Client")),
            (50, "create", Some("OrderService")),
            (51, "save", Some("OrderRepo")),
            (52, "getRepo", Some("OrderService")),
            (52, "save", Some("OrderRepo")),
            (53, "baseRun", Some("BaseService")),
            (54, "create", Some("OrderService")),
            (54, "run", Some("OrderService")),
            (55, "create", None),
        ] {
            assert!(
                calls.contains(&expected),
                "dart missing {expected:?} in {calls:?}"
            );
        }
        assert!(
            !calls.iter().any(|&(line, _, q)| line == 55 && q.is_some()),
            "unexpected dart qualifier on soundness line in {calls:?}"
        );
    }

    #[cfg(feature = "lang-web")]
    #[test]
    fn ruby_and_php_receiver_chains_ivars_nullsafe_unions_and_parent() {
        let mut parsers = Parsers::default();

        let rb = concat!(
            "class OrderService\n",               // 1
            "  def initialize\n",                 // 2
            "    @repo = OrderRepo.new\n",        // 3
            "    @ambig = OrderRepo.new\n",       // 4
            "  end\n",                            // 5
            "  def reset\n",                      // 6
            "    @ambig = OtherRepo.new\n",       // 7
            "  end\n",                            // 8
            "  def demo(raw)\n",                  // 9
            "    svc = OrderService.new\n",       // 10
            "    svc.create\n",                   // 11
            "    svc&.create\n",                  // 12
            "    @repo.save\n",                   // 13
            "    @repo&.save\n",                  // 14
            "    OrderService.new.create\n",      // 15
            "    Mod::OrderService.new.create\n", // 16
            "    self.validate\n",                // 17
            "    @ambig.save\n",                  // 18
            "    raw.create\n",                   // 19
            "  end\n",                            // 20
            "end\n",                              // 21
        );
        let rb_facts = parsers.parse(Grammar::Ruby, rb).unwrap();
        let rb_calls: Vec<(usize, &str, Option<&str>)> = rb_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (11, "create", Some("OrderService")),
            (12, "create", Some("OrderService")),
            (13, "save", Some("OrderRepo")),
            (14, "save", Some("OrderRepo")),
            (15, "create", Some("OrderService")),
            (16, "create", Some("OrderService")),
            (17, "validate", Some("OrderService")),
            (18, "save", None),
            (19, "create", None),
        ] {
            assert!(
                rb_calls.contains(&expected),
                "ruby missing {expected:?} in {rb_calls:?}"
            );
        }
        assert!(
            !rb_calls
                .iter()
                .any(|&(line, _, q)| matches!(line, 18 | 19) && q.is_some()),
            "unexpected ruby qualifier on soundness line in {rb_calls:?}"
        );

        let php = concat!(
            "<?php\n",                                                                      // 1
            "function getService(): OrderService { return new OrderService(); }\n",         // 2
            "class BaseService { public function baseRun(): void {} }\n",                   // 3
            "class Client { public function send(): void {} }\n",                           // 4
            "class OrderRepo { public Client $client; public function save(): void {} }\n", // 5
            "class OrderService extends \\App\\BaseService {\n",                            // 6
            "  private OrderRepo $repo;\n",                                                 // 7
            "  private ?OrderRepo $optRepo;\n",                                             // 8
            "  private OrderRepo|null $unionRepo;\n",                                       // 9
            "  public static function make(): self { return new self(); }\n",               // 10
            "  public function getRepo(): OrderRepo { return $this->repo; }\n",             // 11
            "  public function create(): void {}\n",                                        // 12
            "  public function handle(\n",                                                  // 13
            "    OrderService $svc,\n",                                                     // 14
            "    ?OrderService $opt,\n",                                                    // 15
            "    OrderService|null $un,\n",                                                 // 16
            "    null|OrderService $revUn,\n",                                              // 17
            "    OrderService|OtherService $ambig,\n",                                      // 18
            "    $untyped\n",                                                               // 19
            "  ): void {\n",                                                                // 20
            "    $local = new OrderService();\n",                                           // 21
            "    $local->create();\n",                                                      // 22
            "    (new OrderService())->create();\n",                                        // 23
            "    $svc->create();\n",                                                        // 24
            "    $opt?->create();\n",                                                       // 25
            "    $un?->create();\n",                                                        // 26
            "    $revUn?->create();\n",                                                     // 27
            "    $this->repo->save();\n",                                                   // 28
            "    $this->optRepo?->save();\n",                                               // 29
            "    $this->unionRepo?->save();\n",                                             // 30
            "    $this->getRepo()->save();\n",                                              // 31
            "    $this->getRepo()->client->send();\n",                                      // 32
            "    getService()->getRepo()->save();\n",                                       // 33
            "    self::make()->create();\n",                                                // 34
            "    static::make()->create();\n",                                              // 35
            "    parent::baseRun();\n",                                                     // 36
            "    $ambig->create();\n",                                                      // 37
            "    $untyped->create();\n",                                                    // 38
            "  }\n",                                                                        // 39
            "}\n",                                                                          // 40
        );
        let php_facts = parsers.parse(Grammar::Php, php).unwrap();
        let php_calls: Vec<(usize, &str, Option<&str>)> = php_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();

        for expected in [
            (22, "create", Some("OrderService")),
            (23, "create", Some("OrderService")),
            (24, "create", Some("OrderService")),
            (25, "create", Some("OrderService")),
            (26, "create", Some("OrderService")),
            (27, "create", Some("OrderService")),
            (28, "save", Some("OrderRepo")),
            (29, "save", Some("OrderRepo")),
            (30, "save", Some("OrderRepo")),
            (31, "getRepo", Some("OrderService")),
            (31, "save", Some("OrderRepo")),
            (32, "send", Some("Client")),
            (33, "getRepo", Some("OrderService")),
            (33, "save", Some("OrderRepo")),
            (34, "make", Some("OrderService")),
            (34, "create", Some("OrderService")),
            (35, "make", Some("OrderService")),
            (35, "create", Some("OrderService")),
            (36, "baseRun", Some("BaseService")),
            (37, "create", None),
            (38, "create", None),
        ] {
            assert!(
                php_calls.contains(&expected),
                "php missing {expected:?} in {php_calls:?}"
            );
        }
        assert!(
            !php_calls
                .iter()
                .any(|&(line, _, q)| matches!(line, 37 | 38) && q.is_some()),
            "unexpected php qualifier on soundness line in {php_calls:?}"
        );
    }

    #[test]
    fn enterprise_mobile_receiver_inference_handles_malformed_and_cyclic_inputs_without_panic() {
        let mut parsers = Parsers::default();
        #[cfg(feature = "lang-jvm")]
        {
            let _ = parsers.parse(
                Grammar::Java,
                "class A extends B { A f() { var x = x; (( ) x).m(); for (var o : o) { o.run(); } super.m(); } }\nclass B extends A {}\n",
            );
            let _ = parsers.parse(
                Grammar::Kotlin,
                "class A : B() { fun f() { val x = x; (x as ).m(); x?.?.m(); x!!.m(); for (o in o) { o.run() }; o.map { it.m() }; super.m() } }\nclass B : A()\n",
            );
        }
        #[cfg(feature = "lang-dotnet")]
        {
            let _ = parsers.parse(
                Grammar::CSharp,
                "class A : B { void F() { var x = x; (()x).M(); (x as )?.M(); foreach (var o in o) { o.M(); } base.M(); } }\nclass B : A {}\n",
            );
        }
        #[cfg(feature = "lang-apple")]
        {
            let _ = parsers.parse(
                Grammar::Swift,
                "class A: B { func f() { let x = x; if let a = a { a.m() }; guard let b = b else {}; for o in o { o.m() }; o.map { $0.m() }; super.m() } }\nclass B: A {}\n",
            );
        }
        #[cfg(feature = "lang-web")]
        {
            let _ = parsers.parse(
                Grammar::Dart,
                "class A extends B { void f() { var x = x; (x as ).m(); for (var o in o) { o.m(); } super.m(); x..m(); } }\nclass B extends A {}\n",
            );
            let _ = parsers.parse(
                Grammar::Ruby,
                "class A < B\n  def f; x = x; @a = @a; x&.m; @a.m; end\nend\nclass B < A; end\n",
            );
            let _ = parsers.parse(
                Grammar::Php,
                "<?php class A extends B { function f($x) { $a = $a; $a?->m(); parent::m(); (new )->m(); } } class B extends A {}\n",
            );
        }
        let _ = &mut parsers;
    }

    #[cfg(feature = "lang-core")]
    #[test]
    fn cpp_and_c_receivers_smart_ptrs_this_qualified_calls_and_includes() {
        let mut parsers = Parsers::default();
        let cpp = concat!(
            "#include <memory>\n",                                                 // 1
            "#include <optional>\n",                                               // 2
            "#include <vector>\n",                                                 // 3
            "#include \"local/header.hpp\"\n",                                     // 4
            "#include \"../common/types.h\"\n",                                    // 5
            "class Client { public: void send() {} };\n",                          // 6
            "class OrderRepo { public: Client* client; void save() {} };\n",       // 7
            "class Order { public: void total() {} };\n",                          // 8
            "class BaseService { public: void base_run() {} };\n",                 // 9
            "namespace billing {\n",                                               // 10
            "class OrderService : public BaseService {\n",                         // 11
            "public:\n",                                                           // 12
            "  std::unique_ptr<OrderRepo> repo;\n",                                // 13
            "  OrderRepo* get_repo() { return repo.get(); }\n",                    // 14
            "  void validate() {}\n",                                              // 15
            "  void create();\n",                                                  // 16
            "  static void boot() {}\n",                                           // 17
            "  template <typename U> void run() {}\n",                             // 18
            "};\n",                                                                // 19
            "void helper() {}\n",                                                  // 20
            "}\n",                                                                 // 21
            "void billing::OrderService::create() {\n",                            // 22
            "  this->validate();\n",                                               // 23
            "  this->base_run();\n",                                               // 24
            "  repo->save();\n",                                                   // 25
            "  this->repo->client->send();\n",                                     // 26
            "}\n",                                                                 // 27
            "class LocalSvc {\n",                                                  // 28
            "public:\n",                                                           // 29
            "  void step() {}\n",                                                  // 30
            "  void run();\n",                                                     // 31
            "};\n",                                                                // 32
            "void LocalSvc::run() {\n",                                            // 33
            "  this->step();\n",                                                   // 34
            "}\n",                                                                 // 35
            "template <typename T> class Box { public: void push(); };\n",         // 36
            "template <typename T> void Box<T>::push() {}\n",                      // 37
            "using OrderPtr = std::unique_ptr<billing::OrderService>;\n",          // 38
            "billing::OrderService& get_service();\n",                             // 39
            "template <typename T> void generic_fn(T& item) { item.create(); }\n", // 40
            "void demo(\n",                                                        // 41
            "  billing::OrderService* param_ptr,\n",                               // 42
            "  const billing::OrderService& param_ref,\n",                         // 43
            "  std::weak_ptr<billing::OrderService> wp,\n",                        // 44
            "  std::optional<billing::OrderService> opt,\n",                       // 45
            "  std::vector<Order> orders,\n",                                      // 46
            "  std::vector<std::unique_ptr<billing::OrderService>> svcs,\n",       // 47
            "  void* raw_void\n",                                                  // 48
            ") {\n",                                                               // 49
            "  billing::OrderService svc;\n",                                      // 50
            "  svc.create();\n",                                                   // 51
            "  billing::OrderService* p = &svc;\n",                                // 52
            "  p->create();\n",                                                    // 53
            "  (*p).create();\n",                                                  // 54
            "  billing::OrderService& r = svc;\n",                                 // 55
            "  r.create();\n",                                                     // 56
            "  (&r)->create();\n",                                                 // 57
            "  param_ptr->create();\n",                                            // 58
            "  param_ref.create();\n",                                             // 59
            "  std::unique_ptr<billing::OrderService> up;\n",                      // 60
            "  up->create();\n",                                                   // 61
            "  up.get()->create();\n",                                             // 62
            "  (*up).create();\n",                                                 // 63
            "  std::shared_ptr<billing::OrderService> sp;\n",                      // 64
            "  sp->create();\n",                                                   // 65
            "  auto mk_u = std::make_unique<billing::OrderService>();\n",          // 66
            "  mk_u->create();\n",                                                 // 67
            "  auto mk_u2 = make_unique<billing::OrderService>();\n",              // 68
            "  mk_u2->create();\n",                                                // 69
            "  auto mk_s = std::make_shared<billing::OrderService>();\n",          // 70
            "  mk_s->create();\n",                                                 // 71
            "  auto mk_s2 = make_shared<billing::OrderService>();\n",              // 72
            "  mk_s2->create();\n",                                                // 73
            "  auto* raw_new = new billing::OrderService();\n",                    // 74
            "  raw_new->create();\n",                                              // 75
            "  auto moved = std::move(mk_u);\n",                                   // 76
            "  moved->create();\n",                                                // 77
            "  auto cast_p = static_cast<billing::OrderService*>(raw_void);\n",    // 78
            "  cast_p->create();\n",                                               // 79
            "  OrderPtr aliased;\n",                                               // 80
            "  aliased->create();\n",                                              // 81
            "  wp.lock()->create();\n",                                            // 82
            "  if (auto locked = wp.lock()) { locked->create(); }\n",              // 83
            "  opt->create();\n",                                                  // 84
            "  opt.value().create();\n",                                           // 85
            "  (*opt).create();\n",                                                // 86
            "  get_service().get_repo()->client->send();\n",                       // 87
            "  up->run<int>();\n",                                                 // 88
            "  for (const auto& o : orders) { o.total(); }\n",                     // 89
            "  orders[0].total();\n",                                              // 90
            "  orders.front().total();\n",                                         // 91
            "  for (auto& s : svcs) { s->create(); }\n",                           // 92
            "  billing::OrderService::boot();\n",                                  // 93
            "  OrderService::boot();\n",                                           // 94
            "  billing::helper();\n",                                              // 95
            "  up.reset();\n",                                                     // 96
            "  opt.has_value();\n",                                                // 97
            "  wp.expired();\n",                                                   // 98
            "  auto unknown = make_mystery();\n",                                  // 99
            "  unknown->create();\n",                                              // 100
            "  std::string s;\n",                                                  // 101
            "  s.size();\n",                                                       // 102
            "}\n",                                                                 // 103
        );
        let facts = parsers.parse(Grammar::Cpp, cpp).unwrap();

        // Only quoted relative includes become imports, marked wildcard.
        let imports: Vec<(&str, bool)> = facts
            .imports
            .iter()
            .map(|i| (i.path.as_str(), i.wildcard))
            .collect();
        assert_eq!(
            imports,
            vec![("local/header.hpp", true), ("../common/types.h", true)]
        );

        let defs: Vec<(&str, &str, &str)> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str(), d.path.as_str()))
            .collect();
        for expected in [
            ("class", "OrderService", "OrderService"),
            ("method", "create", "billing::OrderService::create"),
            ("method", "run", "LocalSvc::run"),
            ("method", "push", "Box::push"),
            ("type", "OrderPtr", "OrderPtr"),
        ] {
            assert!(
                defs.contains(&expected),
                "cpp missing def {expected:?} in {defs:?}"
            );
        }
        // Same-file prototype `LocalSvc::run` is deduplicated in favor of the out-of-line definition.
        assert_eq!(
            defs.iter()
                .filter(|&&(_, _, p)| p == "LocalSvc::run")
                .count(),
            1,
            "duplicate LocalSvc::run in {defs:?}"
        );

        let calls: Vec<(usize, &str, Option<&str>, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| {
                (
                    r.line,
                    r.name.as_str(),
                    r.qualifier.as_deref(),
                    owner_of(&facts, r),
                )
            })
            .collect();
        for expected in [
            (
                23,
                "validate",
                Some("OrderService"),
                Some("billing::OrderService::create"),
            ),
            (
                24,
                "base_run",
                Some("OrderService"),
                Some("billing::OrderService::create"),
            ),
            (
                25,
                "save",
                Some("OrderRepo"),
                Some("billing::OrderService::create"),
            ),
            (
                26,
                "send",
                Some("Client"),
                Some("billing::OrderService::create"),
            ),
            (34, "step", Some("LocalSvc"), Some("LocalSvc::run")),
            (51, "create", Some("OrderService"), Some("demo")),
            (53, "create", Some("OrderService"), Some("demo")),
            (54, "create", Some("OrderService"), Some("demo")),
            (56, "create", Some("OrderService"), Some("demo")),
            (57, "create", Some("OrderService"), Some("demo")),
            (58, "create", Some("OrderService"), Some("demo")),
            (59, "create", Some("OrderService"), Some("demo")),
            (61, "create", Some("OrderService"), Some("demo")),
            (62, "create", Some("OrderService"), Some("demo")),
            (63, "create", Some("OrderService"), Some("demo")),
            (65, "create", Some("OrderService"), Some("demo")),
            (67, "create", Some("OrderService"), Some("demo")),
            (69, "create", Some("OrderService"), Some("demo")),
            (71, "create", Some("OrderService"), Some("demo")),
            (73, "create", Some("OrderService"), Some("demo")),
            (75, "create", Some("OrderService"), Some("demo")),
            (77, "create", Some("OrderService"), Some("demo")),
            (79, "create", Some("OrderService"), Some("demo")),
            (81, "create", Some("OrderService"), Some("demo")),
            (82, "create", Some("OrderService"), Some("demo")),
            (83, "create", Some("OrderService"), Some("demo")),
            (84, "create", Some("OrderService"), Some("demo")),
            (85, "create", Some("OrderService"), Some("demo")),
            (86, "create", Some("OrderService"), Some("demo")),
            (87, "get_repo", Some("OrderService"), Some("demo")),
            (87, "send", Some("Client"), Some("demo")),
            (88, "run", Some("OrderService"), Some("demo")),
            (89, "total", Some("Order"), Some("demo")),
            (90, "total", Some("Order"), Some("demo")),
            (91, "total", Some("Order"), Some("demo")),
            (92, "create", Some("OrderService"), Some("demo")),
            (93, "boot", Some("OrderService"), Some("demo")),
            (94, "boot", Some("OrderService"), Some("demo")),
            (95, "helper", None, Some("demo")),
        ] {
            assert!(
                calls.contains(&expected),
                "cpp missing call {expected:?} in {calls:?}"
            );
        }
        // Soundness: wrapper methods, template parameters, unknown locals, and std::string never get false qualifiers.
        for soundness_line in [40, 95, 96, 97, 98, 100, 102] {
            assert!(
                !calls
                    .iter()
                    .any(|&(line, _, q, _)| line == soundness_line && q.is_some()),
                "unexpected cpp qualifier on soundness line {soundness_line} in {calls:?}"
            );
        }

        // Plain C: `#include "local/order.h"` and `struct OrderService* svc; svc->create();`
        let c_src = concat!(
            "#include <stdio.h>\n",
            "#include \"local/order.h\"\n",
            "struct OrderService { void (*create)(void); };\n",
            "void run(struct OrderService* svc) {\n",
            "  svc->create();\n",
            "}\n",
        );
        let c_facts = parsers.parse(Grammar::C, c_src).unwrap();
        assert_eq!(c_facts.imports.len(), 1);
        assert_eq!(c_facts.imports[0].path, "local/order.h");
        assert!(c_facts.imports[0].wildcard);
        let c_calls: Vec<(usize, &str, Option<&str>, Option<&str>)> = c_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| {
                (
                    r.line,
                    r.name.as_str(),
                    r.qualifier.as_deref(),
                    owner_of(&c_facts, r),
                )
            })
            .collect();
        assert!(
            c_calls.contains(&(5, "create", Some("OrderService"), Some("run"))),
            "c missing struct pointer call in {c_calls:?}"
        );
    }

    #[cfg(feature = "lang-systems")]
    #[test]
    fn zig_tests_imports_struct_methods_and_receivers() {
        let mut parsers = Parsers::default();
        let zig = concat!(
            "const std = @import(\"std\");\n",                             // 1
            "const mod = @import(\"./foo.zig\");\n",                       // 2
            "const Helper = @import(\"./helper.zig\").Helper;\n",          // 3
            "pub usingnamespace @import(\"./extra.zig\");\n",              // 4
            "const OrderRepo = struct {\n",                                // 5
            "    pub fn save(self: *OrderRepo) void { _ = self; }\n",      // 6
            "};\n",                                                        // 7
            "const Order = struct {\n",                                    // 8
            "    pub fn total(self: *const Order) void { _ = self; }\n",   // 9
            "};\n",                                                        // 10
            "const OrderService = struct {\n",                             // 11
            "    const Self = @This();\n",                                 // 12
            "    repo: *OrderRepo,\n",                                     // 13
            "    pub fn init(repo: *OrderRepo) Self {\n",                  // 14
            "        return .{ .repo = repo };\n",                         // 15
            "    }\n",                                                     // 16
            "    pub fn create(self: *Self) void {\n",                     // 17
            "        self.validate();\n",                                  // 18
            "        self.repo.save();\n",                                 // 19
            "        _ = Self.init(self.repo);\n",                         // 20
            "    }\n",                                                     // 21
            "    pub fn validate(self: *const Self) void { _ = self; }\n", // 22
            "};\n",                                                        // 23
            "fn openService() !OrderService {\n",                          // 24
            "    return OrderService{ .repo = undefined };\n",             // 25
            "}\n",                                                         // 26
            "fn generic(x: anytype) void {\n",                             // 27
            "    x.create();\n",                                           // 28
            "}\n",                                                         // 29
            "pub fn run(opt: ?OrderService, orders: []const Order) !void {\n", // 30
            "    var repo = OrderRepo{};\n",                               // 31
            "    const svc = OrderService.init(&repo);\n",                 // 32
            "    svc.create();\n",                                         // 33
            "    const opened = try openService();\n",                     // 34
            "    opened.create();\n",                                      // 35
            "    if (opt) |s| {\n",                                        // 36
            "        s.create();\n",                                       // 37
            "    }\n",                                                     // 38
            "    for (orders) |o| {\n",                                    // 39
            "        o.total();\n",                                        // 40
            "    }\n",                                                     // 41
            "    const unknown = makeUnknown();\n",                        // 42
            "    unknown.create();\n",                                     // 43
            "    mod.func();\n",                                           // 44
            "}\n",                                                         // 45
            "test \"creates order\" {\n",                                  // 46
            "    var repo = OrderRepo{};\n",                               // 47
            "    const svc = OrderService.init(&repo);\n",                 // 48
            "    svc.create();\n",                                         // 49
            "    mod.func();\n",                                           // 50
            "}\n",                                                         // 51
            "test {\n",                                                    // 52
            "    mod.func();\n",                                           // 53
            "}\n",                                                         // 54
        );
        let facts = parsers.parse(Grammar::Zig, zig).unwrap();

        let imports: Vec<_> = facts
            .imports
            .iter()
            .map(|i| {
                (
                    i.path.as_str(),
                    i.namespace.as_deref(),
                    i.wildcard,
                    i.reexport,
                    i.bindings
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_str()))
                        .collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            imports,
            vec![
                ("std", Some("std"), false, false, vec![]),
                ("./foo.zig", Some("mod"), false, false, vec![]),
                (
                    "./helper.zig",
                    None,
                    false,
                    false,
                    vec![("Helper", "Helper")]
                ),
                ("./extra.zig", None, true, true, vec![]),
            ]
        );
        assert_eq!(facts.import_ranges.len(), 4);

        let defs: Vec<(&str, &str, &str, bool)> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str(), d.path.as_str(), d.test))
            .collect();
        for expected in [
            ("struct", "OrderService", "OrderService", false),
            ("method", "init", "OrderService::init", false),
            ("method", "create", "OrderService::create", false),
            ("method", "validate", "OrderService::validate", false),
            ("function", "run", "run", false),
            ("test", "\"creates order\"", "\"creates order\"", true),
            ("test", "\"test\"", "\"test\"", true),
        ] {
            assert!(
                defs.contains(&expected),
                "zig missing def {expected:?} in {defs:?}"
            );
        }
        // Pure `@import` declarations are imports, not bogus constants.
        assert!(
            !defs
                .iter()
                .any(|&(_, name, _, _)| matches!(name, "std" | "mod" | "Helper")),
            "unexpected zig import in defs: {defs:?}"
        );

        let calls: Vec<(usize, &str, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.line, r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        for expected in [
            (18, "validate", Some("OrderService")),
            (19, "save", Some("OrderRepo")),
            (20, "init", Some("OrderService")),
            (32, "init", Some("OrderService")),
            (33, "create", Some("OrderService")),
            (35, "create", Some("OrderService")),
            (37, "create", Some("OrderService")),
            (40, "total", Some("Order")),
            (44, "func", Some("mod")),
            (48, "init", Some("OrderService")),
            (49, "create", Some("OrderService")),
            (50, "func", Some("mod")),
            (53, "func", Some("mod")),
        ] {
            assert!(
                calls.contains(&expected),
                "zig missing call {expected:?} in {calls:?}"
            );
        }
        for soundness_line in [28, 43] {
            assert!(
                !calls
                    .iter()
                    .any(|&(line, _, q)| line == soundness_line && q.is_some()),
                "unexpected zig qualifier on soundness line {soundness_line} in {calls:?}"
            );
        }

        // File-as-struct `const Self = @This();` keeps top-level `self.helper()` unqualified.
        let file_struct = concat!(
            "const Self = @This();\n",
            "pub fn run(self: *Self) void { self.helper(); }\n",
            "pub fn helper(self: *Self) void { _ = self; }\n",
        );
        let fs_facts = parsers.parse(Grammar::Zig, file_struct).unwrap();
        let fs_calls: Vec<(&str, Option<&str>)> = fs_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| (r.name.as_str(), r.qualifier.as_deref()))
            .collect();
        assert!(
            fs_calls.contains(&("helper", None)),
            "file-as-struct should keep self.helper unqualified: {fs_calls:?}"
        );
    }

    #[cfg(feature = "lang-systems")]
    #[test]
    fn elixir_modules_aliases_imports_tests_and_calls() {
        let mut parsers = Parsers::default();
        let ex = concat!(
            "defmodule MyApp.Checkout do\n",                     // 1
            "  alias MyApp.Orders\n",                            // 2
            "  alias MyApp.Billing, as: Bill\n",                 // 3
            "  alias MyApp.{Shipping, Audit}\n",                 // 4
            "  alias __MODULE__.Validator\n",                    // 5
            "  import MyApp.Helpers, only: [format_total: 1]\n", // 6
            "  import MyApp.Utils\n",                            // 7
            "  require Logger\n",                                // 8
            "\n",                                                // 9
            "  def run(attrs) do\n",                             // 10
            "    Orders.create(attrs)\n",                        // 11
            "    attrs |> Orders.create()\n",                    // 12
            "    Bill.charge(attrs)\n",                          // 13
            "    Shipping.dispatch(attrs)\n",                    // 14
            "    Orders.Item.build(attrs)\n",                    // 15
            "    Validator.check(attrs)\n",                      // 16
            "    MyApp.Orders.list()\n",                         // 17
            "    __MODULE__.local_helper(attrs)\n",              // 18
            "    local_helper(attrs)\n",                         // 19
            "    format_total(10)\n",                            // 20
            "    attrs.total\n",                                 // 21
            "  end\n",                                           // 22
            "\n",                                                // 23
            "  defp local_helper(attrs), do: attrs\n",           // 24
            "  def ready when true, do: :ok\n",                  // 25
            "end\n",                                             // 26
            "\n",                                                // 27
            "defmodule MyApp.CheckoutTest do\n",                 // 28
            "  use ExUnit.Case\n",                               // 29
            "  alias MyApp.Orders\n",                            // 30
            "\n",                                                // 31
            "  test \"creates an order\" do\n",                  // 32
            "    Orders.create(%{})\n",                          // 33
            "  end\n",                                           // 34
            "\n",                                                // 35
            "  test \"with context\", %{user: u} do\n",          // 36
            "    Orders.create(u)\n",                            // 37
            "  end\n",                                           // 38
            "end\n",                                             // 39
        );
        let facts = parsers.parse(Grammar::Elixir, ex).unwrap();

        let defs: Vec<(&str, &str, &str, bool)> = facts
            .definitions
            .iter()
            .map(|d| (d.kind.as_str(), d.name.as_str(), d.path.as_str(), d.test))
            .collect();
        for expected in [
            ("module", "MyApp.Checkout", "MyApp.Checkout", false),
            ("function", "run", "MyApp.Checkout::run", false),
            (
                "function",
                "local_helper",
                "MyApp.Checkout::local_helper",
                false,
            ),
            ("function", "ready", "MyApp.Checkout::ready", false),
            ("module", "MyApp.CheckoutTest", "MyApp.CheckoutTest", false),
            (
                "test",
                "\"creates an order\"",
                "MyApp.CheckoutTest::\"creates an order\"",
                true,
            ),
            (
                "test",
                "\"with context\"",
                "MyApp.CheckoutTest::\"with context\"",
                true,
            ),
        ] {
            assert!(
                defs.contains(&expected),
                "elixir missing def {expected:?} in {defs:?}"
            );
        }

        // All Elixir imports keep `namespace: None` so index.rs resolves via module definitions.
        assert!(facts.imports.iter().all(|i| i.namespace.is_none()));
        let import_paths: Vec<&str> = facts.imports.iter().map(|i| i.path.as_str()).collect();
        for expected in [
            "MyApp.Orders",
            "MyApp.Billing",
            "MyApp.Shipping",
            "MyApp.Audit",
            "MyApp.Checkout.Validator",
            "MyApp.Helpers",
            "MyApp.Utils",
            "Logger",
            "ExUnit.Case",
        ] {
            assert!(
                import_paths.contains(&expected),
                "elixir missing import {expected} in {import_paths:?}"
            );
        }

        // Multi-alias emits module references for both Shipping and Audit.
        let mod_refs: Vec<&str> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Reference)
            .map(|r| r.name.as_str())
            .collect();
        for expected in [
            "MyApp.Orders",
            "MyApp.Shipping",
            "MyApp.Audit",
            "ExUnit.Case",
        ] {
            assert!(
                mod_refs.contains(&expected),
                "elixir missing module ref {expected} in {mod_refs:?}"
            );
        }

        let calls: Vec<(usize, &str, Option<&str>, Option<&str>)> = facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Call)
            .map(|r| {
                (
                    r.line,
                    r.name.as_str(),
                    r.qualifier.as_deref(),
                    owner_of(&facts, r),
                )
            })
            .collect();
        for expected in [
            (
                11,
                "create",
                Some("MyApp.Orders"),
                Some("MyApp.Checkout::run"),
            ),
            (
                12,
                "create",
                Some("MyApp.Orders"),
                Some("MyApp.Checkout::run"),
            ),
            (
                13,
                "charge",
                Some("MyApp.Billing"),
                Some("MyApp.Checkout::run"),
            ),
            (
                14,
                "dispatch",
                Some("MyApp.Shipping"),
                Some("MyApp.Checkout::run"),
            ),
            (
                15,
                "build",
                Some("MyApp.Orders.Item"),
                Some("MyApp.Checkout::run"),
            ),
            (
                16,
                "check",
                Some("MyApp.Checkout.Validator"),
                Some("MyApp.Checkout::run"),
            ),
            (
                17,
                "list",
                Some("MyApp.Orders"),
                Some("MyApp.Checkout::run"),
            ),
            (
                18,
                "local_helper",
                Some("MyApp.Checkout"),
                Some("MyApp.Checkout::run"),
            ),
            (
                19,
                "local_helper",
                Some("MyApp.Checkout"),
                Some("MyApp.Checkout::run"),
            ),
            (
                20,
                "format_total",
                Some("MyApp.Helpers"),
                Some("MyApp.Checkout::run"),
            ),
            (
                33,
                "create",
                Some("MyApp.Orders"),
                Some("MyApp.CheckoutTest::\"creates an order\""),
            ),
            (
                37,
                "create",
                Some("MyApp.Orders"),
                Some("MyApp.CheckoutTest::\"with context\""),
            ),
        ] {
            assert!(
                calls.contains(&expected),
                "elixir missing call {expected:?} in {calls:?}"
            );
        }
        assert!(
            !calls
                .iter()
                .any(|&(line, _, q, _)| line == 21 && q.is_some()),
            "map field access attrs.total should stay unqualified: {calls:?}"
        );
    }

    #[cfg(all(
        feature = "lang-core",
        feature = "lang-jvm",
        feature = "lang-dotnet",
        feature = "lang-web"
    ))]
    #[test]
    fn modern_http_routes_across_ts_python_go_java_csharp_php_and_ruby() {
        let mut parsers = Parsers::default();

        // 1. TS/JS: Hono, Fastify, Elysia, axios, ky, $fetch
        let ts = concat!(
            "function getOrder() {}\n",
            "function createOrder() {}\n",
            "function patchOrder() {}\n",
            "function deleteOrder() {}\n",
            "function ping() {}\n",
            "function adminStats() {}\n",
            "const honoApi = new Hono().basePath('/api/v1');\n",
            "honoApi.get('/orders/:id', getOrder);\n",
            "honoApi.on('PATCH', '/orders/:id', patchOrder);\n",
            "const adminApp = new Hono();\n",
            "adminApp.get('/stats', adminStats);\n",
            "honoApi.route('/admin', adminApp);\n",
            "fastify.get('/api/health', ping);\n",
            "fastify.route({ method: ['GET', 'HEAD'], url: '/api/ping', handler: ping });\n",
            "function orderPlugin(f: any) {\n",
            "  f.get('/orders/:id', getOrder);\n",
            "}\n",
            "fastify.register(orderPlugin, { prefix: '/api/v2' });\n",
            "new Elysia({ prefix: '/api/v3' })\n",
            "  .get('/orders/:id', getOrder)\n",
            "  .post('/orders', createOrder, { body: schema });\n",
            "elysiaApp.group('/api/v4', (g: any) => g.delete('/orders/:id', deleteOrder));\n",
            "const apiAxios = axios.create({ baseURL: '/api/v1' });\n",
            "const apiKy = ky.create({ prefixUrl: '/api/v2' });\n",
            "const apiFetch = $fetch.create({ baseURL: '/api/v3' });\n",
            "async function clients(id: string) {\n",
            "  await axios.get('/api/orders');\n",
            "  await axios.post('/api/orders', {});\n",
            "  await axios.put(`/api/orders/${id}`, {});\n",
            "  await axios.patch(`/api/orders/${id}`, {});\n",
            "  await apiAxios.delete('/orders/' + id);\n",
            "  await ky.get('/api/items');\n",
            "  await apiKy.post('items', { json: {} });\n",
            "  await $fetch('/api/orders');\n",
            "  await $fetch(`/api/orders/${id}`, { method: 'DELETE' });\n",
            "  await apiFetch('/orders', { method: 'POST' });\n",
            "}\n",
        );
        let ts_facts = parsers.parse(Grammar::TypeScript, ts).unwrap();
        let ts_routes: Vec<_> = ts_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    ts_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        for expected in [
            (Some(HttpMethod::Get), "/api/v1/orders/:param", "getOrder"),
            (
                Some(HttpMethod::Patch),
                "/api/v1/orders/:param",
                "patchOrder",
            ),
            (Some(HttpMethod::Get), "/api/v1/admin/stats", "adminStats"),
            (Some(HttpMethod::Get), "/api/health", "ping"),
            (Some(HttpMethod::Get), "/api/ping", "ping"),
            (Some(HttpMethod::Head), "/api/ping", "ping"),
            (Some(HttpMethod::Get), "/api/v2/orders/:param", "getOrder"),
            (Some(HttpMethod::Get), "/api/v3/orders/:param", "getOrder"),
            (Some(HttpMethod::Post), "/api/v3/orders", "createOrder"),
            (
                Some(HttpMethod::Delete),
                "/api/v4/orders/:param",
                "deleteOrder",
            ),
        ] {
            assert!(
                ts_routes.contains(&expected),
                "ts missing route {expected:?} in {ts_routes:?}"
            );
        }
        let ts_clients: Vec<_> = ts_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Route)
            .map(|r| (r.qualifier.as_deref(), r.name.as_str()))
            .collect();
        for expected in [
            (Some("GET"), "/api/orders"),
            (Some("POST"), "/api/orders"),
            (Some("PUT"), "/api/orders/:param"),
            (Some("PATCH"), "/api/orders/:param"),
            (Some("DELETE"), "/api/v1/orders/:param"),
            (Some("GET"), "/api/items"),
            (Some("POST"), "/api/v2/items"),
            (Some("DELETE"), "/api/orders/:param"),
            (Some("POST"), "/api/v3/orders"),
        ] {
            assert!(
                ts_clients.contains(&expected),
                "ts missing client route {expected:?} in {ts_clients:?}"
            );
        }

        // 2. Python: FastAPI APIRouter + include_router, Flask Blueprint + register_blueprint,
        //    Django path/re_path, httpx & requests clients
        let py = concat!(
            "router = APIRouter(prefix=\"/orders\")\n",
            "@router.get(\"/{id}\")\n",
            "def get_order(id: int): pass\n",
            "@router.post(path=\"/\")\n",
            "def create_order(): pass\n",
            "app.include_router(router, prefix=\"/api/v1\")\n",
            "bp = Blueprint(\"items\", __name__, url_prefix=\"/items\")\n",
            "@bp.route(\"/<int:id>\", methods=[\"DELETE\"])\n",
            "def delete_item(id: int): pass\n",
            "app.register_blueprint(bp, url_prefix=\"/api/v2\")\n",
            "async def fetch_all(oid: str):\n",
            "    httpx.get(f\"/api/v1/orders/{oid}\")\n",
            "    httpx.post(\"/api/v1/orders\")\n",
            "    requests.get(\"/api/v2/items\")\n",
            "    requests.request(\"PATCH\", \"/api/v2/items/\" + oid)\n",
            "    with httpx.AsyncClient(base_url=\"/api/v1\") as client:\n",
            "        await client.delete(\"/orders/1\")\n",
        );
        let py_facts = parsers.parse(Grammar::Python, py).unwrap();
        let py_routes: Vec<_> = py_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    py_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            py_routes,
            vec![
                (Some(HttpMethod::Get), "/api/v1/orders/:param", "get_order"),
                (Some(HttpMethod::Post), "/api/v1/orders", "create_order"),
                (
                    Some(HttpMethod::Delete),
                    "/api/v2/items/:param",
                    "delete_item"
                ),
            ]
        );
        let py_clients: Vec<_> = py_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Route)
            .map(|r| (r.qualifier.as_deref(), r.name.as_str()))
            .collect();
        for expected in [
            (Some("GET"), "/api/v1/orders/:param"),
            (Some("POST"), "/api/v1/orders"),
            (Some("GET"), "/api/v2/items"),
            (Some("PATCH"), "/api/v2/items/:param"),
            (Some("DELETE"), "/api/v1/orders/1"),
        ] {
            assert!(
                py_clients.contains(&expected),
                "py missing client route {expected:?} in {py_clients:?}"
            );
        }

        // Standalone Django urls.py
        let django = concat!(
            "from django.urls import path, re_path, include\n",
            "from . import views\n",
            "sub_patterns = [\n",
            "    path(\"orders/<int:id>/\", views.order_detail),\n",
            "]\n",
            "urlpatterns = [\n",
            "    path(\"api/v1/\", include(sub_patterns)),\n",
            "    re_path(r\"^api/items/(?P<pk>[0-9]+)/$\", views.item_detail),\n",
            "]\n",
        );
        let dj_facts = parsers.parse(Grammar::Python, django).unwrap();
        let dj_routes: Vec<_> = dj_facts
            .routes
            .iter()
            .map(|r| (r.method, r.path.as_str()))
            .collect();
        assert_eq!(
            dj_routes,
            vec![(None, "/api/v1/orders/:param"), (None, "/api/items/:param")]
        );
        assert!(
            dj_facts.references.iter().any(|r| r.kind == Kind::Reference
                && r.name == "order_detail"
                && r.qualifier.as_deref() == Some("views")),
            "django urls.py should reference views.order_detail: {:?}",
            dj_facts.references
        );

        // 3. Go: Go 1.22+ `GET /api/orders/{id}`, Gin/Echo/Fiber/Chi groups & nested Route
        let go = concat!(
            "package api\n",
            "func getOrder() {}\n",
            "func createOrder() {}\n",
            "func updateOrder() {}\n",
            "func deleteOrder() {}\n",
            "func health() {}\n",
            "func register(mux *http.ServeMux, r *gin.Engine, e *echo.Echo, app *fiber.App) {\n",
            "\tmux.HandleFunc(\"GET /api/orders/{id}\", getOrder)\n",
            "\tmux.Handle(\"POST /api/orders\", http.HandlerFunc(createOrder))\n",
            "\tapi := r.Group(\"/api\")\n",
            "\tv1 := api.Group(\"/v1\")\n",
            "\tv1.GET(\"/orders/:id\", getOrder)\n",
            "\tv1.POST(\"\", createOrder)\n",
            "\te.POST(\"/api/echo\", createOrder)\n",
            "\tapp.All(\"/api/fiber\", health)\n",
            "\tr.Group(\"/api/chained\").DELETE(\"/orders/:id\", deleteOrder)\n",
            "\tr.Route(\"/api/chi\", func(sub chi.Router) {\n",
            "\t\tsub.Get(\"/orders/{id}\", getOrder)\n",
            "\t\tsub.Method(\"PUT\", \"/orders/{id}\", updateOrder)\n",
            "\t})\n",
            "\thttp.Get(\"/api/health\")\n",
            "\thttp.NewRequest(\"POST\", \"/api/orders\", nil)\n",
            "}\n",
        );
        let go_facts = parsers.parse(Grammar::Go, go).unwrap();
        let go_routes: Vec<_> = go_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    go_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        for expected in [
            (Some(HttpMethod::Get), "/api/orders/:param", "getOrder"),
            (Some(HttpMethod::Post), "/api/orders", "createOrder"),
            (Some(HttpMethod::Get), "/api/v1/orders/:param", "getOrder"),
            (Some(HttpMethod::Post), "/api/v1", "createOrder"),
            (Some(HttpMethod::Post), "/api/echo", "createOrder"),
            (None, "/api/fiber", "health"),
            (
                Some(HttpMethod::Delete),
                "/api/chained/orders/:param",
                "deleteOrder",
            ),
            (Some(HttpMethod::Get), "/api/chi/orders/:param", "getOrder"),
            (
                Some(HttpMethod::Put),
                "/api/chi/orders/:param",
                "updateOrder",
            ),
        ] {
            assert!(
                go_routes.contains(&expected),
                "go missing route {expected:?} in {go_routes:?}"
            );
        }
        let go_clients: Vec<_> = go_facts
            .references
            .iter()
            .filter(|r| r.kind == Kind::Route)
            .map(|r| (r.qualifier.as_deref(), r.name.as_str()))
            .collect();
        assert!(
            go_clients.contains(&(Some("GET"), "/api/health")),
            "{go_clients:?}"
        );
        assert!(
            go_clients.contains(&(Some("POST"), "/api/orders")),
            "{go_clients:?}"
        );

        // 4. Java JAX-RS, C# Minimal API, PHP Symfony & Laravel, Ruby Sinatra
        let java = concat!(
            "@Path(\"/api/orders\")\n",
            "class OrdersResource {\n",
            "  @GET @Path(\"/{id}\") void show() {}\n",
            "}\n",
        );
        let java_facts = parsers.parse(Grammar::Java, java).unwrap();
        assert_eq!(
            java_facts
                .routes
                .iter()
                .map(|r| (r.method, r.path.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some(HttpMethod::Get), "/api/orders/:param")]
        );

        let cs = concat!(
            "class Program {\n",
            "  static void GetOrder() {}\n",
            "  static void Main() {\n",
            "    var api = app.MapGroup(\"/api/v1\");\n",
            "    api.MapGet(\"/orders/{id}\", GetOrder);\n",
            "  }\n",
            "}\n",
        );
        let cs_facts = parsers.parse(Grammar::CSharp, cs).unwrap();
        assert_eq!(
            cs_facts
                .routes
                .iter()
                .map(|r| (r.method, r.path.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some(HttpMethod::Get), "/api/v1/orders/:param")]
        );

        let php = concat!(
            "<?php\n",
            "#[Route('/api/orders')]\n",
            "class OrderController {\n",
            "  #[Route('/{id}', methods: ['GET'])]\n",
            "  public function show() {}\n",
            "}\n",
            "Route::prefix('/api/v2')->group(function () {\n",
            "  Route::post('/orders/{id}', [OrderController::class, 'show']);\n",
            "});\n",
        );
        let php_facts = parsers.parse(Grammar::Php, php).unwrap();
        let php_routes: Vec<_> = php_facts
            .routes
            .iter()
            .map(|r| {
                (
                    r.method,
                    r.path.as_str(),
                    php_facts.definitions[r.handler].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            php_routes,
            vec![
                (Some(HttpMethod::Get), "/api/orders/:param", "show"),
                (Some(HttpMethod::Post), "/api/v2/orders/:param", "show"),
            ]
        );

        let rb = concat!(
            "class OrdersApp < Sinatra::Base\n",
            "  get '/api/orders/:id' do\n",
            "    'ok'\n",
            "  end\n",
            "end\n",
        );
        let rb_facts = parsers.parse(Grammar::Ruby, rb).unwrap();
        assert_eq!(
            rb_facts
                .routes
                .iter()
                .map(|r| (r.method, r.path.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some(HttpMethod::Get), "/api/orders/:param")]
        );
    }

    #[test]
    fn cpp_zig_elixir_malformed_and_cyclic_inputs_do_not_panic() {
        let mut parsers = Parsers::default();
        #[cfg(feature = "lang-core")]
        {
            let _ = parsers.parse(
                Grammar::Cpp,
                "using A = B; using B = A; class X : public Y {}; class Y : public X {}; void f() { auto x = x; x->m(); (*x).m(); static_cast<>(x)->m(); }\n",
            );
        }
        #[cfg(feature = "lang-systems")]
        {
            let _ = parsers.parse(
                Grammar::Zig,
                "const S = struct { const Self = @This(); fn f(self: *Self) void { const x = x; x.m(); self.; } }; test { @import(); }\n",
            );
            let _ = parsers.parse(
                Grammar::Elixir,
                "defmodule A do alias __MODULE__.{}; alias ; import , only: []; def f() do A..b(); end end\n",
            );
        }
        let _ = &mut parsers;
    }
}
