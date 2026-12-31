mod arena;
mod ast;
mod ast_visitor;
mod bind;
mod capture;
mod codegen;
mod diagnostics;
mod interner;
mod ir;
mod lines;
mod parser;
mod scanner;
mod typechecker;
mod types;

use std::time::Instant;

use indexmap::IndexMap;
use inkwell::{builder::BuilderError, context::Context, support::LLVMString};
use rustc_hash::FxBuildHasher;

use crate::{
    ast::AstNodes, bind::Binder, codegen::Codegen, diagnostics::Diagnostics, interner::StrInterner,
    ir::Lowering, parser::Parser, typechecker::TypeChecker,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Error {
    Parse,
    Bind,
    TypeCheck,
    Codegen(String),
    Runtime,
}

impl From<BuilderError> for Error {
    fn from(value: BuilderError) -> Self {
        Self::Codegen(value.to_string())
    }
}

impl From<LLVMString> for Error {
    fn from(value: LLVMString) -> Self {
        Self::Codegen(value.to_string())
    }
}

type FxIndexMap<K, V> = IndexMap<K, V, FxBuildHasher>;

#[cfg(not(debug_assertions))]
type P<T> = std::rc::Rc<T>;

/// Easier to debug. Rc doesn't show elements in debugger.
#[cfg(debug_assertions)]
type P<T> = Box<T>;

#[inline(always)]
fn stack_safe<T>(f: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(32 * 1024, 1024 * 1024, f)
}

fn lower_and_compile(source: &str, diagnostics: &mut Diagnostics) -> Result<(), Error> {
    let ast = &mut AstNodes::new();
    let interner = &mut StrInterner::new();
    let mut parser = Parser::new(source, ast, interner, diagnostics);
    let nodes = parser.parse()?;

    let binder = Binder::new(ast, interner, diagnostics);
    let bind_ctx = binder.bind(&nodes)?;

    let checker = TypeChecker::new(ast, interner, diagnostics, bind_ctx);
    let mut ty_ctx = checker.check(&nodes)?;

    let lowering = Lowering::new(ast, &mut ty_ctx, interner);
    let body = lowering.lower(&nodes);

    let context = Context::create();
    let codegen = Codegen::new(source, &body, &mut ty_ctx, interner, &context)?;
    codegen.generate()?;
    Ok(())
}

fn main() {
    let source = include_str!("../test.craft");

    let start = Instant::now();
    let mut diagnostics = Diagnostics::new();
    match lower_and_compile(source, &mut diagnostics) {
        Ok(()) => {}
        Err(e) => {
            diagnostics.print(source);
            println!("{e:?}");
        }
    }
    println!("Took {:?}", start.elapsed());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(source: &str) -> Result<(), Error> {
        let mut diagnostics = Diagnostics::new();
        let code = lower_and_compile(source, &mut diagnostics);
        diagnostics.print(source);
        code?;
        Ok(())
    }

    fn run_ok(source: &str) {
        run(source).expect("OK");
    }

    fn run_err(source: &str, error: Error) {
        assert_eq!(run(source).unwrap_err(), error)
    }

    #[test]
    fn test_simple() {
        let source = r#"
            let x = 1 + 2 / 3;
            print(x);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_neg() {
        let source = r#"
            let x = -2;
            let y = -x;
            print(x);
            print(y);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_simple_logic() {
        let source = r#"
            let x = 1 == 2 || 1 == 3;
            print(x);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_simple_big() {
        let source = r#"
            let x: u64 = 1 + 2 / 3 - 4 * 5 * (1 - 2);
            x = 12;
            let y = if x == 12 || x == 2 && x > 1 { x + 1 } else if x > 12 { x + 2 } else { x + 3 };
            fn foo(a: u64, b: u64) -> u64 {
                if a > b {
                    return 0;
                }
                a + b
            }
            print(foo(foo(1, 2), x));
        "#;
        run_ok(source)
    }

    #[test]
    fn test_and_or() {
        let source = r#"
            let x = 1;
            if x == 12 && x > 1 { print(x + 1); }
            if x == 1 || x > 1 {  print(x + 2); }
            if x == 1 && x > 1 {  print(x + 3); }
            if x == 12 || x > 1 { print(x + 4); }
        "#;
        run_ok(source)
    }

    #[test]
    fn test_fn_return() {
        let source = r#"
            fn foo(x: f64) -> f64 { x + 1.0 }
            let x = 1.0;
            print(1.0 + foo(x));
        "#;
        run_ok(source)
    }

    #[test]
    fn test_fn_duplicate_param() {
        let source = r#"
            fn foo(n: f64, n: f64) -> f64 { n + 1 }
        "#;
        run_err(source, Error::Bind);
    }

    #[test]
    fn test_tuple() {
        let source = r#"
            let s = (1, false, (44.0, 20));
            print(s.2.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_tuple_2() {
        let source = r#"
            fn foo(a: f64, b: f64) -> f64 { 1.0 }
            let f: fn(f64, f64) -> f64 = foo;
            let a: (f64, (f64, f64)) = (1.0, (2.0, 3.0));
            foo(a.0, a.1.0);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_tuple_assign_fields() {
        let source = r#"
            let foo = (10, "hello world", true);
            print(foo.0);
            print(foo.1);
            print(foo.2);

            foo.0 = 20;
            foo.1 = "bye world";
            print(foo.0);
            print(foo.1);
            print(foo.2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_tuples_fail_mismatch_inner() {
        let source = r#"
            fn foo(a: f64, b: f64) -> f64 { 1.0 }
            let f: fn(f64, f64) -> f64 = foo;
            let a: (f64, (f64)) = (1.0, (2.0, 3.0));
            foo(a.0, (a.1).0);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_struct() {
        let source = r#"
            struct Foo {
                a: f64
            }
            fn bar(f: Foo) -> f64 {
                f.a + 10.0
            }
            let foo = Foo {
                a: 10.0
            };
            print(bar(foo));
        "#;
        run_ok(source)
    }

    #[test]
    fn test_struct_multiple_fields() {
        let source = r#"
            struct Foo {
                a: u64,
                b: string,
                c: bool
            }

            let foo = Foo {
                a: 17,
                b: "hello world",
                c: true
            };

            print(foo.b);
            print(foo.a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_struct_nested() {
        let source = r#"
            struct Foo {
                a: u64,
                b: string,
                c: bool
            }

            struct Bar {
                a: u64,
                b: Foo,
                c: bool
            }

            fn foo_function() {
                let foo = Foo {
                    a: 10 + 3 + 4,
                    b: "hello world",
                    c: true == false != true
                };

                print(foo.b);
                print(foo.a);
            }

            let foo = Foo {
                a: 10 + 3 + 4,
                b: "hello world",
                c: true == false != true
            };

            print(foo.b);
            print(foo.a);

            let bar = Bar {
                a: 20,
                b: foo,
                c: false
            };
            print(bar.b.a);
            print(foo);

            foo_function();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_struct_multiple_fields_assign_in_different_order() {
        let source = r#"
            struct Foo {
                a: u64,
                b: string,
                c: bool
            }

            let foo = Foo {
                c: true,
                a: 10,
                b: "hello world"
            };

            print(foo.b);
            print(foo.c);
            print(foo.a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_struct_assign_fields() {
        let source = r#"
            struct Foo {
                a: i64,
                b: string,
                c: bool
            }

            let foo = Foo {
                a: 10,
                b: "hello world",
                c: true
            };
            print(foo.a);
            print(foo.b);

            foo.a = 20;
            foo.b = "bye world";
            print(foo.a);
            print(foo.b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_struct_non_existent_field() {
        let source = r#"
            struct Foo {
                a: f64
            }
            let foo = Foo {
                a: 10,
                b: 20
            };
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_struct_missing_field() {
        let source = r#"
            struct Foo {
                a: f64,
                b: f64
            }
            let foo = Foo {
            };
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_struct_wrong_typ() {
        let source = r#"
            struct Foo {
                a: f64
            }
            let foo = Foo {
                a: true
            };
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_bad_addition() {
        let source = r#"
            true + 1;
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_missing_declaration() {
        let source = r#"
            let a = b + 1;
        "#;
        run_err(source, Error::Bind);
    }

    #[test]
    fn test_duplicate_field_in_struct() {
        let source = r#"
            struct Foo {
                a: f64,
                a: f64
            }
        "#;
        run_err(source, Error::Parse);
    }

    #[test]
    fn test_duplicate_struct() {
        let source = r#"
            struct Foo {}
            struct Foo {}
        "#;
        run_err(source, Error::Bind);
    }

    #[test]
    fn test_unit() {
        let source = r#"
            let x: () = ();
        "#;
        run_ok(source);
    }

    #[test]
    fn huge_nesting() {
        let mut s = String::new();
        for _ in 0..1_000_000 {
            s.push_str("fn foo(){");
        }
        s.push_str("1 + 1;");
        for _ in 0..1_000_000 {
            s.push('}');
        }
        run_ok(&s);
    }

    #[test]
    fn test_for() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_for_without_init() {
        let source = r#"
            let i = 0;
            for (; i < 10; i += 1) {
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_for_without_init_and_incr() {
        let source = r#"
            let i = 0;
            for (; i < 10;) {
                print(i);
                i += 1;
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_equivalent_while() {
        let source = r#"
            let i = 0;
            while i < 10 {
                print(i);
                i += 1;
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_for_no_clauses() {
        let source = r#"
            let i = 0;
            for (;;) {
                print(i);
                i += 1;
                if i >= 10 {
                    break;
                }
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_for_break_and_continue() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                if i == 1 {
                    break;
                }
                if i == 2 {
                    continue;
                }
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_for_init_var_outside() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
            }
            i;
        "#;
        run_err(source, Error::Bind);
    }

    #[test]
    fn test_for_missing_first_semicolon() {
        let source = r#"
            for (i = 0 i < 10; i += 1) {
            }
        "#;
        run_err(source, Error::Parse);
    }

    #[test]
    fn test_struct_field_function() {
        let source = r#"
            struct Foo {
                f: fn(f64) -> f64
            }
            fn foo(n: f64) -> f64 { n + 1.0 }
            let f = Foo { f: foo };
            f.f(10.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_identifier_in_condition() {
        let source = r#"
            let i = 1 > 2;
            if i {
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_struct_in_condition() {
        let source = r#"
            struct Foo {}
            if Foo {}
            while Foo {}
        "#;
        run_err(source, Error::Bind);
    }

    #[test]
    fn test_struct_in_condition_parenthesized() {
        let source = r#"
            struct Foo {}
            if (Foo {}) {}
            while (Foo {}) {}
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_assign_block() {
        let source = r#"
            let a = 10.0;
            a = a + 1.0 - 4.0 / 2.0 * 1.2;
            print(a);
            a = {
                let b = 20.0;
                b + 1.0
            };
            print(a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_if() {
        let source = r#"
            let a = 10;
            if a > 10 {
                print(a);
            } else {
                print(5);
            }
            print(4);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while() {
        let source = r#"
            let a = 10;
            while a > 0 {
                print(a);
                a = a - 1;
            }
            print(100);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_break() {
        let source = r#"
            let i = 0;
            while true {
                print(i);
                i += 1;
                if i == 10 {
                    break;
                }
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_continue() {
        let source = r#"
            let i = 0;
            while true {
                print(i);
                i += 1;
                if i < 10 {
                    continue;
                }
                break;
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_loop() {
        let source = r#"
            let a = 10;
            loop {
                if a <= 0 {
                    break;
                }
                print(a);
                a = a - 1;
            }
            print(100);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_loop_continue() {
        let source = r#"
            let i = 0;
            loop {
                print(i);
                i += 1;
                if i < 10 {
                    continue;
                }
                break;
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_loop_diverges() {
        let source = r#"
            fn foo() -> string {
                let i = 0;
                loop {
                    print(i);
                    i += 1;
                    if i == 10 {
                        return "hello";
                    }
                }
            }

            print(foo());
        "#;
        run_ok(source);
    }

    #[test]
    fn test_loop_break_expr() {
        let source = r#"
            fn foo() -> string {
                let i = 0;
                loop {
                    print(i);
                    i += 1;
                    if i == 10 {
                        break "hello";
                    }
                }
            }

            print(foo());
        "#;
        run_ok(source);
    }

    #[test]
    fn test_loop_break_expr_mismatch() {
        let source = r#"
            fn foo() {
                let i = 0;
                loop {
                    print(i);
                    i += 1;
                    if i == 10 {
                        break "hello";
                    }
                }
            }

            print(foo());
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_functions() {
        let source = r#"
            fn foo(n: f64) {
                print(n);
            }

            foo(10.0);
            foo(20.0);
            foo(30.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_recursion() {
        let source = r#"
            fn fib(n: u64) -> u64 {
                if n < 2 {
                    return n;
                }
                fib(n - 1) + fib(n - 2)
            }

            print(fib(35));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_string() {
        let source = r#"
            let s = "hello world";
            print(s);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_function() {
        let source = r#"
            fn foo<T, U>(a: T, b: U) -> (T, U) {
                (a, b)
            }

            let f: fn(f64, bool) -> (f64, bool) = foo;
            print(f(10.0, true).0);
            print(f(20.0, false).0);
            print(foo("hello", 10).0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_nested_generic_functions() {
        let source = r#"
            fn foo<T>(a: T) -> T {
                fn foo<T>(a: T, b: T) -> (T, T) {
                    (a, b)
                }

                foo(a, a).1
            }
            print(foo(10));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_function_with_generic_args_fail_unbound_type_param() {
        let source = r#"
            fn foo<T, U>(a: T, b: fn(T) -> string) -> string {
                b(a)
            }

            fn bar<T>(t: T) -> string {
                "Hello world"
            }

            print(foo(10, bar));
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_function_with_generic_args_ok() {
        let source = r#"
            fn foo<T>(a: T, b: fn(T) -> string) -> string {
                b(a)
            }

            fn bar<T>(t: T) -> string {
                "Hello world"
            }

            print(foo(10, bar));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_unify_with_regular() {
        let source = r#"
            fn foo<T>(a: T) -> T {
                a
            }
            fn bar(n: f64) -> f64 {
                n + 1.0
            }
            let x = if false { foo } else { bar };
            print(x(10.0));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_unify_with_regular_fail() {
        let source = r#"
            fn foo<T>(a: T) -> T {
                a
            }
            fn bar(n: f64) -> f64 {
                n + 1.0
            }
            let x = if true { foo } else { bar };
            print(x(10));
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_recursive_types() {
        let source = r#"
            struct Foo {
                a: Bar
            }
            struct Bar {
                a: Foo
            }
            struct Baz {
                a: Baz
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_tuple_struct() {
        let source = r#"
            struct Bar(f64);
            struct Foo(f64, string, Bar);
            let bar = Bar(10.0);
            let foo = Foo(20.0, "hello", bar);
            print(foo.0);
            print(foo.1);
            print(foo.2);
            print(foo.2.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_tuple_struct_repro_issue() {
        let source = r#"
            struct Bar(u64);
            struct Foo(u64, Bar);
            print(Bar(200).0);
            print(Foo(10, Bar(1000)).1.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_tuple_struct_constructor_as_value() {
        let source = r#"
            struct Foo(u64, string, i64);
            let c = Foo;
            let foo = c(10, "hello", -14);
            print(foo.0);
            print(foo.1);
            print(foo.2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_empty_tuple_struct() {
        let source = r#"
            struct Foo();
            let foo = Foo();
            print(foo);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_array() {
        let source = r#"
            let a = [1.0, 2.0, 3.0];
            print(a);

            let b: [f64; 3] = a;
            print(b[2]);

            fn foo(n: f64) -> [f64; 8] {
                [n; 8]
            }
            print(foo(10.0)[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_array_repeat() {
        let source = r#"
            let a = [10; 4000];
            print(a[100]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_integer() {
        let source = r#"
            let a = 1;
            let b = [1, 2, 3];
            print(b[a]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_negative_u64() {
        let source = r#"
            let a: u64 = 10;
            print(-a);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_negative_integer_default() {
        let source = r#"
            let a = -1;
            print(a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_assign_negative_integer_to_u64() {
        let source = r#"
            let a: u64 = -1;
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_negative_u64_late_resolution() {
        let source = r#"
            let a = 10;
            print(-a);
            let b: u64 = a;
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_repro_codegen_number_where_int_type_expected() {
        let source = r#"
            fn foo(n: u64) -> [u64; 20] {
                [n; 20]
            }
            print(foo(10000000012028230)[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_fn_equality() {
        let source = r#"
            fn foo() {}
            fn bar() {}

            print(foo == foo);
            print(foo == bar);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_obj_equality() {
        let source = r#"
            struct Foo {}
            let a = Foo {};
            let b = Foo {};

            print(a == a);
            print(a == b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_tuple_equality() {
        let source = r#"
            let a = (1, 2, 3);
            let b = (1, 2, 3);

            print(a == a);
            print(a == b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_nested_arrays_simplest() {
        let source = r#"
            let a = [[1],[2],[3]];
            print(a[1][0] == 2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_nested_arrays_simple() {
        let source = r#"
            let a = [[1,2,3],[4, 5, 6]];
            print(a[1][2] == 6);

            let b = [[1; 2]; 3];
            print(b[1][1] == 1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_nested_arrays_using_generic_method() {
        let source = r#"
            fn ten_of<T>(value: T) -> [T; 10] {
                [value; 10]
            }

            let a = ten_of(ten_of(ten_of(5)));
            print(a[0][0][0]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_printer() {
        let source = r#"
            fn foo<T>(n: T) {
                print(n);
            }

            foo(1);
            foo("Hello");
            foo(30.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_chain() {
        let source = r#"
            fn foo<T>(n: T) {
                bar(n);
            }

            fn bar<U>(n: U) {
                baz(n);
            }

            fn baz<X>(n: X) {
                print(n);
            }

            foo(1);
            foo(2);
            foo("Hello");
            foo(30.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_printer_cannot_infer() {
        let source = r#"
            fn foo<T>(n: T) {
                print(n);
            }

            foo(foo);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_function_value() {
        let source = r#"
            fn foo<T>(n: T) {
                print(n);
            }

            let f = foo;
            f(10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_duplicate_string_string_table() {
        let source = r#"
            let a = "hello world";
            let b = "hello world";
            let c = "hello world";
            let d = "hello world";
            print(a);
            print(b);
            print(c);
            print(d);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_long_locals() {
        let mut source = String::new();
        for i in 0..1000 {
            source.push_str(&format!("let a{i} = {i};"))
        }
        for i in 0..1000 {
            source.push_str(&format!("a{i} = a{i} + 1;"))
        }
        for i in 0..1000 {
            source.push_str(&format!("print(a{i});"))
        }
        run_ok(&source);
    }

    #[test]
    fn test_locals_in_block() {
        let source = r#"
            let a = 1;
            {
                let b = 2;
                let c = 3;
            }
            let d = 4;
            print(d);

            let x = {
                let y = {
                    let z = 10;
                    z * 2
                };
                y + 5
            };
            print(x);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_function_implicit_return() {
        let source = r#"
            fn foo() -> u64 {
                let a = 10;
                let b = 20;
                a + b
            }

            print(foo());
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_basic() {
        let source = r#"
            let a = 1 + 2 - 3;
            if a < 1 {
                a = 20;
            }
            print(a + 10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_unreachable_in_loop() {
        let source = r#"
            for(let i = 0; i < 10; i += 1) {
                print(i);
                continue;
                print(i + 1);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_if_only() {
        let source = r#"
            let a = 1;
            if a == 1 {
                a = 2;
            }
            print(a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_if_else() {
        let source = r#"
            let a = 1;
            if a == 1 {
                a = 2;
            } else {
                a = 3;
            }
            print(a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_block_with_single_expr() {
        let source = r#"
            let a = { 10 };
            let b = {
                { 10 } + 12
            };
            print(a);
            print(b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_for_loop() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_for_loop_with_continue() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                if i == 5 {
                    continue;
                }
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_for_loop_with_unconditional_continue() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                print(i);
                continue;
                print(20);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_for_loop_with_break() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                if i == 5 {
                    break;
                }
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_lower_for_loop_with_unconditional_break() {
        let source = r#"
            let x = 0;
            for (let i = 0; i < 10; i += 1) {
                print(i);
                break;
                print(20);
                x = x + 1;
            }
            assert(x == 0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_loop() {
        let source = r#"
            let i = 0;
            while i < 10 {
                print(i);
                i += 1;
            }
            assert(i == 10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_with_continue() {
        let source = r#"
            let i = 0;
            while i < 10 {
                i += 1;
                if i == 5 {
                    continue;
                }
                print(i);
            }
            assert(i == 10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_with_unconditional_continue() {
        let source = r#"
            let i = 0;
            while i < 10 {
                i += 1;
                continue;
                print(i);
            }
            assert(i == 10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_with_break() {
        let source = r#"
            let i = 0;
            while i < 10 {
                if i == 5 {
                    break;
                }
                print(i);
                i += 1;
            }
            assert(i == 5);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_while_with_unconditional_break() {
        let source = r#"
            let i = 0;
            while i < 10 {
                i += 1;
                break;
                print(i);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dse_assign() {
        let source = r#"
            let i = 1;
            i += 1;
            i = 3;
            print(i);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dse_logic() {
        let source = r#"
            let x = 1 == 2 || 1 == 3;
        "#;
        run_ok(source)
    }

    #[test]
    fn test_dse_if() {
        let source = r#"
            if true {
                print(1);
            }
        "#;
        run_ok(source)
    }

    #[test]
    fn test_function_void() {
        let source = r#"
            fn foo(a: u64, b: u64, c: u64) {
                print(a + b + c);
            }

            let f = foo;
            let a = 10;
            let r = f(a + 2, a + 4, a + 6 + 7 + 8 + 9);
            assert(r == ());
        "#;
        run_ok(source)
    }

    #[test]
    fn test_u64_div_by_zero() {
        let source = r#"
            let a: u64 = 1;
            print(a / 0);
        "#;
        run_err(source, Error::Runtime)
    }

    #[test]
    fn test_i64_div_by_zero() {
        let source = r#"
            let a: i64 = 1;
            print(a / 0);
        "#;
        run_err(source, Error::Runtime)
    }

    #[test]
    fn test_f64_div_by_zero() {
        let source = r#"
            let a: f64 = 1.0;
            print(a / 0.0);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_array_out_of_bounds() {
        let source = r#"
            let a = [1];
            print(a[1]);
        "#;
        run_err(source, Error::Runtime)
    }

    #[test]
    fn test_explicit_return_at_the_end() {
        let source = r#"
            fn foo() -> u64 {
                return 10;
            }
            assert(foo() == 10);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_bad_implicit_return_after_return() {
        let source = r#"
            fn foo() -> u64 {
                return 10;
                "hello"
            }
            print(foo());
        "#;
        run_err(source, Error::TypeCheck)
    }

    #[test]
    fn test_explicit_return_expr_at_the_end() {
        let source = r#"
            fn foo() -> u64 {
                return 10
            }
            assert(foo() == 10);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_explicit_return_at_the_end_in_block() {
        let source = r#"
            fn foo() -> u64 {
                {
                    return 10;
                }
            }
            assert(foo() == 10);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_explicit_return_expr_at_the_end_in_block() {
        let source = r#"
            fn foo() -> u64 {
                {
                    return 10
                }
            }
            assert(foo() == 10);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_no_return() {
        let source = r#"
            fn foo() -> u64 {
            }
            print(foo());
        "#;
        run_err(source, Error::TypeCheck)
    }

    #[test]
    fn test_if_diverges() {
        let source = r#"
            fn foo() -> u64 {
                let x = if 1 == 2 {
                    return 0;
                } else {
                    50
                };
                x + 2
            }

            assert(foo() == 52);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_if_diverges_2() {
        let source = r#"
            fn foo() -> u64 {
                if 1 == 2 {
                    return 0;
                } else {
                    return 2;
                }
            }

            assert(foo() == 2);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_if_diverges_3() {
        let source = r#"
            fn foo() -> u64 {
                if 1 == 2 || return 1 {
                    return 0;
                } else {
                    return 2;
                }
            }

            assert(foo() == 1);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_if_diverges_4() {
        let source = r#"
            fn foo() -> u64 {
                if 1 == 2 || return 1 {
                    return 0;
                };
            }

            print(foo());
        "#;
        run_err(source, Error::TypeCheck)
    }

    #[test]
    fn test_if_diverges_5() {
        let source = r#"
            fn foo() -> u64 {
                if return 1 {
                    return 0;
                };
            }

            assert(foo() == 1);
        "#;
        run_ok(source)
    }

    #[test]
    fn test_nested_calls() {
        let source = r#"
            fn add(a: u64, b: u64) -> u64 { return a + b; }

            assert(add(3, add(4, 5)) == 12);
        "#;
        run_ok(source)
    }

    #[test]
    fn break_continue_diverges() {
        let source = r#"
            for (let i = 0; i < 10; i += 1) {
                let x = if i == 0 {
                    break;
                } else if i == 1 {
                    continue;
                } else {
                    20
                };
                print(x);
            }
        "#;
        run_ok(source)
    }

    #[test]
    fn test_empty_array_with_no_type_info() {
        let source = r#"
            let a = [];
            print(a);
        "#;
        run_err(source, Error::TypeCheck)
    }

    #[test]
    fn test_safepoint() {
        let source = r#"
            struct Foo {
                a: string,
                b: &[string; 3]
            }

            fn bar(a: string, b: &[string; 3]) -> &Foo {
                box Foo { a: a, b: b }
            }

            let s = "keep";
            let foo = bar("hello", &["world", "war", "z"]);
            print(s);

            let x = foo.b;
            print("123");
            print(x[1]);
            unbox foo;
        "#;
        run_ok(source)
    }

    #[test]
    fn test_generic_isolation_from_inner() {
        let source = r#"
            fn foo<T>(t: T) {
                fn bar(t: T) {}
            }
        "#;
        run_err(source, Error::Bind)
    }

    #[test]
    fn test_stress_heap_alloc() {
        let source = r#"
            struct Pair { a: u64, b: string }

            fn make(i: u64) -> &Pair {
                box Pair { a: i, b: "tmp" }
            }

            let keep = Pair { a: 42, b: "keeper" };
            let keep_str = &"survivor";

            let total = 0;
            for (let i = 0; i < 10000; i += 1) {
                let p = make(i);
                total = total + p.a;
                unbox p;
            }

            assert(total == 49995000);
            assert(keep.a == 42);
            print(keep.b);
            print(*keep_str);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_stress_heap_arrays() {
        let source = r#"
            fn make(n: u64) -> &[u64] {
                box [n; n]
            }

            let keep = &5000;

            let total = 0;
            for (let i = 0; i < 1000000; i += 1) {
                let p = make(10000);
                total = total + p[9999];
                unbox p;
            }

            print(*keep);
            print(total);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_stress_heap_deeper() {
        let source = r#"
            struct Inner { text: string }
            struct Outer { id: u64, inner: &Inner }
            struct Pair { a: u64, b: string }

            fn make(i: u64) -> &Pair {
                box Pair { a: i, b: "tmp" }
            }

            let keep = Outer { id: 7, inner: &Inner { text: "deep survivor" } };
            let keep_str = "survivor";

            let total = 0;
            for (let i = 0; i < 10000; i += 1) {
                let p = make(i);
                total = total + p.a;
                unbox p;
            }

            assert(total == 49995000);
            assert(keep.id == 7);
            print(keep.inner.text);
            print(keep_str);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_huge_arrays() {
        let source = r#"
            fn foo() -> u64 {
                let x = 0;
                for (let i = 0; i < 10000; i += 1) {
                    let a = [i; 100000];
                    x += a[99999];
                }
                x
            }
            print(foo());
        "#;
        run_ok(source);
    }

    #[test]
    fn test_array_length() {
        let source = r#"
            let a = [1,2,3];
            assert(a.length == 3);
            let b = [a; 20];
            assert(b.length == 20);
            print(b.length);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_array_length_cannot_assign() {
        let source = r#"
            let a = [1,2,3];
            a.length = 1;
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_struct_with_length_property() {
        let source = r#"
            struct Foo { length: u64 }
            let foo = Foo { length: 1 };
            assert(foo.length == 1);
            foo.length = 2;
            assert(foo.length == 2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_growable_array() {
        let source = r#"
            struct Vec<T> {
                arr: &[T],
                len: u64,
                default: T
            }

            fn new_vec<T>(default: T) -> Vec<T> {
                Vec {
                    arr: box [],
                    len: 0,
                    default: default
                }
            }

            fn push<T>(vec: &Vec<T>, value: T) {
                reserve(vec, 1);
                vec.arr[vec.len] = value;
                vec.len = vec.len + 1;
            }

            fn reserve<T>(vec: &Vec<T>, additional: u64) {
                let required = vec.len + additional;
                if vec.arr.length >= required {
                    return;
                }
                if vec.arr.length * 2 > required {
                    required = vec.arr.length * 2;
                }
                let new_arr = box [vec.default; required];
                for (let i = 0; i < vec.arr.length; i += 1) {
                    new_arr[i] = vec.arr[i];
                }
                unbox vec.arr;
                vec.arr = new_arr;
            }

            fn get<T>(vec: &Vec<T>, index: u64) -> T {
                assert(index < vec.len);
                vec.arr[index]
            }

            fn pop<T>(vec: &Vec<T>) -> T {
                assert(vec.len > 0);
                let value = vec.arr[vec.len - 1];
                vec.arr[vec.len - 1] = vec.default;
                vec.len = vec.len - 1;
                value
            }

            {
                let a = new_vec(0);
                for (let i = 0; i < 100; i += 1) {
                    push(&a, i);
                }

                print(a.len);
                print(a.arr.length);
                while a.len > 0 {
                    print(pop(&a));
                }
                unbox a.arr;
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct_minimal() {
        let source = r#"
            struct Foo<T> {
                a: T,
                b: u64
            }

            let foo = Foo { a: 10.0, b: 1 };
            print(foo.a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct() {
        let source = r#"
            struct Foo<T> {
                a: T,
                b: u64
            }

            struct Bar<T, U>(T, U);

            let foo_f64 = Foo { a: 10.0, b: 1 };
            let foo_string = Foo { a: "hello", b: 1 };
            print(foo_f64.a);
            print(foo_string.a);

            let bar = Bar(10, 20.0);
            print(bar.0);
            print(bar.1);
            let bar2 = Bar("hello", foo_f64);
            print(bar2.0);
            print(bar2.1.a);

            let b = Bar;
            let x = b(5, 6);
            print(x.0);
            print(x.1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct_unbound_type_param() {
        let source = r#"
            struct Foo<T, U> {
                a: T,
                b: u64
            }

            let foo = Foo { a: 10, b: 10 };
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_struct_explicit_type_args() {
        let source = r#"
            struct Foo<T, U> {
                a: T,
                b: u64
            }

            let foo = Foo::<u64, ()> { a: 10, b: 10 };
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_fn_explicit_type_args() {
        let source = r#"
            fn foo<T, U, V>(t: T) -> T { t }

            let x = foo::<i64, (), ()>(1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_fn_explicit_type_args_fail_unify() {
        let source = r#"
            fn foo<T, U, V>(t: T) -> T { t }

            let x = foo::<f64, (), ()>(1);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_fn_fail_without_explicit_type_args() {
        let source = r#"
            fn foo<T, U, V>(t: T) -> T { t }

            let x = foo(1);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_fn_unify_with_non_generic() {
        let source = r#"
            fn foo<T>(t: T) -> T { t }

            fn bar(n: u64) -> u64 { n + 1 }

            let x = if 1 == 2 { foo } else { bar };
            print(x(20));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_fn_with_extra_generics_unify_with_non_generic() {
        let source = r#"
            fn foo<T, U>(t: T) -> T { t }

            fn bar(n: u64) -> u64 { n + 1 }

            let x = if 1 == 2 { foo::<u64, ()> } else { bar };
            print(x(20));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct_as_type_annotation() {
        let source = r#"
            struct Foo<T, U> {
                a: T,
                b: U
            }

            let f: Foo<u64, f64> = Foo { a: 1, b: 2.0 };
            print(f.b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct_wrong_number_of_args() {
        let source = r#"
            struct Foo<T, U> {
                a: T,
                b: U
            }

            let f: Foo<u64> = Foo { a: 1, b: 2.0 };
            print(f.b);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_struct_nested_type_args() {
        let source = r#"
            struct Foo<T, U> {
                a: T,
                b: U
            }
            let f: Foo<Foo<i64, i64>, Foo<u64, u64>> = Foo { a:  Foo { a: 1, b: 2 }, b:  Foo { a: 3, b: 4 } };
            print(f.b.a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_fail_generic_method() {
        let source = r#"
            struct Foo<T> { t: T }

            fn test<T>(f: Foo<T>, t: T) -> T {
                f.t == t
            }
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_generic_get_set() {
        let source = r#"
            struct Foo<T> { t: T }

            fn get<T>(f: &Foo<T>) -> T {
                f.t
            }

            fn set<T>(f: &Foo<T>, t: T) {
                f.t = t;
            }

            let f = &Foo { t: 20 };
            assert(get(f) == 20);
            set(f, 40);
            assert(get(f) == 40);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct_field_read() {
        let source = r#"
            struct Foo<T> { t: T }
            fn get<T>(f: Foo<T>) -> T { f.t }
            assert(get(Foo { t: 7 }) == 7);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_struct_field_write() {
        let source = r#"
            struct Foo<T> { t: T }
            fn set<T>(f: &Foo<T>, v: T) { f.t = v; }
            let foo = &Foo { t: 1 };
            set(foo, 5);
            assert(foo.t == 5);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_fail_generic_param_mismatch() {
        let source = r#"
            fn bad<T>(x: T) -> T { x == x }
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_fail_outer_type_param_in_nested_fn() {
        let source = r#"
        fn outer<T>(x: T) {
            fn inner(y: T) {}
        }
        "#;
        run_err(source, Error::Bind);
    }

    #[test]
    fn test_generic_chain_monomorphization() {
        let source = r#"
            fn baz<V>(x: V) { print(x); }
            fn bar<U>(n: U) { baz(n); }
            fn foo<T>(n: T) { bar(n); }
            foo(1);
            foo("hello");
            foo(30.0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_generic_same_instantiation_twice() {
        let source = r#"
            fn id<T>(x: T) -> T { x }
            assert(id(1) == 1);
            assert(id(2) == 2);
            assert(id(true));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_fail_unresolved_empty_array() {
        let source = r#"
            let a = [];
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_diverging_branch_in_let() {
        let source = r#"
            let total = 0;
            for (let i = 0; i < 5; i += 1) {
                let x = if i == 0 { continue; } else { 20 };
                total = total + x;
            }
            assert(total == 80);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_return_in_nested_block_as_last_statement() {
        let source = r#"
            fn f() -> u64 { { return 10; }; }
            assert(f() == 10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_fail_missing_return() {
        let source = r#"
            fn f(c: bool) -> u64 { if c { return 1; } }
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_heap_churn() {
        let source = r#"
            struct Inner { text: string }
            struct Outer { id: u64, inner: Inner }
            struct Pair { a: u64, b: string }

            fn make(i: u64) -> &Pair { box Pair { a: i, b: "tmp" } }

            let keep = box Outer { id: 7, inner: Inner { text: "deep survivor" } };
            let total = 0;
            for (let i = 0; i < 10000; i += 1) {
                let p = make(i);
                total = total + p.a;
                unbox p;
            }
            assert(total == 49995000);
            assert(keep.id == 7);
            unbox keep;
        "#;
        run_ok(source);
    }

    #[test]
    fn test_if_else_both_branches_return() {
        let source = r#"
            fn f(c: bool) -> u64 {
                if c { return 1; } else { return 2; }
            }
            assert(f(true) == 1);
            assert(f(false) == 2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_if_else_then_diverges() {
        let source = r#"
            fn f(c: bool) -> u64 {
                let x = if c { return 1; } else { 20 };
                x + 1
            }
            assert(f(true) == 1);
            assert(f(false) == 21);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_if_else_else_diverges() {
        let source = r#"
            fn f(c: bool) -> u64 {
                let x = if c { 20 } else { return 2; };
                x + 1
            }
            assert(f(true) == 21);
            assert(f(false) == 2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_if_else_nested_diverging() {
        let source = r#"
            fn f(a: bool, b: bool) -> u64 {
                if a {
                    if b { return 1; } else { return 2; }
                } else {
                    return 3;
                }
            }
            assert(f(true, true) == 1);
            assert(f(true, false) == 2);
            assert(f(false, true) == 3);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_fail_if_without_else_missing_return() {
        let source = r#"
            fn f(c: bool) -> u64 {
                if c { return 1; }
            }
            f(true);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_binary_never_in_comparison() {
        let source = r#"
            fn f(c: u64) -> bool {
                (return false) > c
            }
            f(1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_never_in_equality() {
        let source = r#"
            fn f(c: bool) -> bool {
                (return false) == c
            }
            f(true);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_never_in_add() {
        let source = r#"
            fn f() -> f64 {
                (return 1.0) + 2.0
            }
            f();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_never_in_add_u64() {
        let source = r#"
            fn f() -> u64 {
                (return 1) + 2
            }
            f();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_never_in_bitwise() {
        let source = r#"
            fn f() -> u64 {
                (return 1) | 2
            }
            f();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_both_never_in_comparison() {
        let source = r#"
            fn f(c: u64) -> bool {
                (return false) > (return false)
            }
            f(1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_both_never_in_equality() {
        let source = r#"
            fn f(c: bool) -> bool {
                (return false) == (return c)
            }
            f(false);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_both_never_in_add() {
        let source = r#"
            fn f() -> u64 {
                (return 1) + (return 1)
            }
            f();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_both_never_in_bitwise() {
        let source = r#"
            fn f() -> u64 {
                (return 1) | (return 2)
            }
            f();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_assign() {
        let source = r#"
            let a = 10;
            a += 20;
            assert(a == 30);
            a -= 10;
            assert(a == 20);
            a *= 10;
            assert(a == 200);
            a /= 20;
            assert(a == 10);
            a |= 1;
            assert(a == 11);
            a &= 1;
            assert(a == 1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_assign_obj() {
        let source = r#"
            struct Foo { a: u64 }

            let a = Foo { a: 10 };
            a.a += 20;
            assert(a.a == 30);
            a.a -= 10;
            assert(a.a == 20);
            a.a *= 10;
            assert(a.a == 200);
            a.a /= 20;
            assert(a.a == 10);
            a.a |= 1;
            assert(a.a == 11);
            a.a &= 1;
            assert(a.a == 1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_assign_array() {
        let source = r#"

            let a = [10];
            a[0] += 20;
            assert(a[0] == 30);
            a[0] -= 10;
            assert(a[0] == 20);
            a[0] *= 10;
            assert(a[0] == 200);
            a[0] /= 20;
            assert(a[0] == 10);
            a[0] |= 1;
            assert(a[0] == 11);
            a[0] &= 1;
            assert(a[0] == 1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_assign_complex() {
        let source = r#"
            fn foo() -> u64 { 0 }

            struct Foo { a: u64 }

            let a = [Foo { a: 10 }];
            a[foo()].a += 20;
            assert(a[foo()].a == 30);
            a[foo()].a -= 10;
            assert(a[foo()].a == 20);
            a[foo()].a *= 10;
            assert(a[foo()].a == 200);
            a[foo()].a /= 20;
            assert(a[foo()].a == 10);
            a[foo()].a |= 1;
            assert(a[foo()].a == 11);
            a[foo()].a &= 1;
            assert(a[foo()].a == 1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_binary_assign_invalid_assign_target() {
        let source = r#"
            let a = 1;
            (a + 1) += 2;
        "#;
        run_err(source, Error::Parse);
    }

    #[test]
    fn test_closure_capture_and_arg() {
        let source = r#"
            let y = 20;
            let s = |x: u64| { x + y };
            assert(s(1) == 21);
            y = 10;
            assert(s(2) == 12);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_no_capture() {
        let source = r#"
            let s = |x: u64| {
                print(x);
            };
            s(1);
            s(2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_no_args() {
        let source = r#"
            let y = 20;
            let s = || {
                print(y);
            };
            s();
            y = 10;
            s();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_and_fn_mix() {
        let source = r#"
            let s = || {
                print(1000);
            };
            fn foo() {
                print(1000);
            }
            let f = if 1 == 2 { foo } else { s };
            f();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_in_loop() {
        let source = r#"
            let arr = [|| { 0 }; 5];
            for (let i = 0; i < 5; i += 1) {
                arr[i] = || { i };
            }
            for (let i = 0; i < 5; i += 1) {
                assert(arr[i]() == 5);
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_nested_capture() {
        let source = r#"
            let y = 20;
            let s = || {
                print(y);
                let x = || {
                    print(y);
                };
                x
            };
            s()();
            y = 10;
            s()();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_nested_capture_no_outer() {
        let source = r#"
            let y = 20;
            let s = || {
                let x = || {
                    print(y);
                };
                x
            };
            s()();
            y = 10;
            s()();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_closure_no_args_fail_typecheck() {
        let source = r#"
            let y = 20;
            let s = || {
                print(y);
            };
            s(11);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_const_prop_for_fn() {
        let source = r#"
            fn foo() {}

            let a = foo;
            let b = a;
            let c = b;
            let d = c;
            d();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_const_prop_for_fn_branches() {
        let source = r#"
            fn foo() { print(1); }
            fn bar() { print(2); }

            let a = foo;
            let b = bar;
            let c = if 1 > 2 { a } else { b };
            let d = c;
            d();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_const_prop_for_fn_in_a_closure() {
        let source = r#"
            fn foo() {}

            let x = || {
                let a = foo;
                let b = a;
                let c = b;
                let d = c;
                d();
            };
            x();
        "#;
        run_ok(source);
    }

    #[test]
    fn test_zst_assign() {
        let source = r#"
            struct Foo {
                f: ()
            }

            let f = Foo { f: () };
            let g = Foo { f: {} };
            if f == g {
                print("Hello");
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_zst_return() {
        let source = r#"
            fn foo() {
                print("hello");
            }
            let f = foo();
            if f == () {
                print("Bar");
            }
        "#;
        run_ok(source);
    }

    #[test]
    fn test_zst_with_generics() {
        let source = r#"
            fn foo<T>(t: T, u: T) -> bool {
                t == u
            }
            let a = foo((), ());
            let b = foo(10, 20);
            let c = foo(true, false);
            let d = foo("hello", "hello");
            print(a);
            print(b);
            print(c);
            print(d);

            struct Foo { a: u64, b: f64, c: bool, d: string }

            print(foo(Foo { a: 10, b: 20.0, c: true, d: "bar" }, Foo { a: 10, b: 20.0, c: true, d: "bar" }));
            print(foo(&Foo { a: 10, b: 20.0, c: true, d: "bar" }, &Foo { a: 10, b: 20.0, c: true, d: "bar" }));
            print(foo(&[0; 1000], &[0; 1000]));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_sized() {
        let source = r#"
            let a = true;
            let b = false;
            let c = 10;
            let d = c + c;
            let e = false;
            print(e);
            print(d);
            print(c);
            print(b);
            print(a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_sized_fn() {
        let source = r#"
            fn foo(n: u64) -> u64 { n }

            print(foo(10));
        "#;
        run_ok(source);
    }

    #[test]
    fn test_sized_fn_unit_return() {
        let source = r#"
            fn foo(n: u64) { print(n); }
            foo(10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_sized_fn_bool_params() {
        let source = r#"
            fn foo(a: bool, b: bool) { print(a == b); }
            foo(true, false);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_sized_struct() {
        let source = r#"
            struct First { a: u64, b: bool }
            struct Mix { a: u64, b: bool, c: (), d: First }

            let m = Mix { a: 10, b: true, c: (), d: First { a: 30, b: true } };
            print(m.a);
            print(m.b);
            print(m.c);
            print(m.d.a);
            print(m.d.b);

            let n = m;
            print(n.a);
            print(n.b);
            print(n.c);
            print(n.d.a);
            print(n.d.b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_sized_struct_return() {
        let source = r#"
            struct First { a: u64, b: bool }
            struct Mix { a: u64, b: bool, c: (), d: First }

            fn foo() -> Mix {
                Mix { a: 10, b: true, c: (), d: First { a: 30, b: true } }
            }

            let f = foo();
            print(f.d.a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_minimal() {
        let source = r#"
            unbox box 10;
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_struct() {
        let source = r#"
            struct Foo { a: u64, b: bool, c: u64 }

            let foo = box Foo { a: 20, b: false, c: 2000 };
            let bar = foo;
            print(foo.a);

            *foo = Foo { a: 30, b: true, c: 20 };
            print(bar.a);

            unbox foo;
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_u64() {
        let source = r#"
            let a: &u64 = box 2000;
            let b = a;
            *b = 1000;
            print(*a);
            unbox a;
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_field() {
        let source = r#"
            struct Foo {
                a: u64,
                b: &Bar,
                c: bool
            }

            struct Bar(u64, u64);

            let foo = Foo {
                a: 100,
                b: box Bar(10, 20),
                c: true
            };
            print(foo.b.0);
            unbox foo.b;
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_all_stack() {
        let source = r#"
            struct Foo { a: [Bar; 2] }
            struct Bar { b: [u64; 2] }

            let foo = Foo {
                a: [Bar { b: [1,2] }, Bar { b: [3,4] } ]
            };
            print(foo.a[1].b[0]);
            foo.a[1].b[0] = 20;
            print(foo.a[1].b[0]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_array_on_heap() {
        let source = r#"
            struct Foo { a: [Bar; 2] }
            struct Bar { b: &[u64; 2] }

            let foo = Foo {
                a: [Bar { b: box [1,2] }, Bar { b: box [3,4] } ]
            };
            print(foo.a[1].b[1]);
            foo.a[1].b[1] = 20;
            print(foo.a[1].b[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_array_on_heap_2() {
        let source = r#"
            struct Foo { a: &[Bar; 2] }
            struct Bar { b: &[u64; 2] }

            let foo = Foo {
                a: box [Bar { b: box [1,2] }, Bar { b: box [3,4] } ]
            };
            print(foo.a[1].b[1]);
            foo.a[1].b[1] = 20;
            print(foo.a[1].b[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_only_struct_on_heap() {
        let source = r#"
            struct Foo { a: &Bar, b: &Bar }
            struct Bar { b: [u64; 2] }

            let foo = Foo {
                a: box Bar { b: [1,2] },
                b: box Bar { b: [3,4] }
            };
            assert(foo.a.b[1] == 2);
            foo.a.b[1] = 20;
            assert(foo.a.b[1] == 20);
            assert(foo.b.b[1] == 4);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_only_struct_on_heap_2() {
        let source = r#"
            struct Foo { a: [&Bar; 2] }
            struct Bar { b: [u64; 2] }

            let foo = Foo {
                a: [box Bar { b: [1,2] }, box Bar { b: [3,4] } ]
            };
            print(foo.a[1].b[1]);
            foo.a[1].b[1] = 20;
            assert(foo.a[1].b[1] == 20);
            assert(foo.a[0].b[1] == 2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_all_on_heap() {
        let source = r#"
            struct Foo { a: &[&Bar; 2] }
            struct Bar { b: &[u64; 2] }

            let foo = Foo {
                a: box [box Bar { b: box [1,2] }, box Bar { b: box [3,4] } ]
            };
            print(foo.a[1].b[1]);
            foo.a[1].b[1] = 20;
            print(foo.a[1].b[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_index_deep_nesting_all_on_heap_minimize() {
        let source = r#"
            struct Foo<T>(T);

            let foo = Foo(box 10);
            let bar = Foo(box foo);
            print(*(*bar.0).0);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_safepoints() {
        let source = r#"
            let a = box 1;
            let b = box 2;
            print(*a);
            print(*b);
            let c = box 3;
            print(*c);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_safepoints_2() {
        let source = r#"
            let x = box 10;

            let a = *x;
            let b = box 20;

            let c = *x;
            let d = box 30;

            assert(a == 10);
            assert(*b == 20);
            assert(c == 10);
            assert(*d == 30);
            assert(*x == 10);

            let e = box 20;
            assert(*e == 20);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_safepoints_zsts() {
        let source = r#"
            let x = box ();

            let a = *x;
            let b = box ();

            let c = *x;
            let d = box ();

            assert(a == ());
            assert(*b == ());
            assert(c == ());
            assert(*d == ());
            assert(*x == ());

            let e = box ();
            assert(*e == ());
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_safepoints_nested_functions() {
        let source = r#"
            fn foo() -> &u64 {
                bar()
            }

            fn bar() -> &u64 {
                box 10
            }

            let a = box 5;
            let b = foo();
            print(*a);
            print(*b);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_heap_safepoints_in_struct() {
        let source = r#"
            struct X { a: &u64, b: &u64 }

            let a = X { a: box 1, b: box 2 };
            let b = box 10;
            assert(*a.a == 1);
            assert(*a.b == 2);
            assert(*b == 10);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array() {
        let source = r#"
            let a: &[i64] = &[20; 100];
            print(a[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_list() {
        let source = r#"
            let a: &[i64] = &[1, 2, 3];
            print(a[1]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_non_constant_len() {
        let source = r#"
            let n = 100;
            let a: &[i64] = &[20; n];
            print(a[1]);
            let b = &10;
            assert(*b == 10);
            print(a[0]);
        "#;
        run_err(source, Error::TypeCheck);
    }

    #[test]
    fn test_dyn_heap_array() {
        let source = r#"
            let len = 100;
            let a = box [20; len];
            print(a[1]);
            let b = box 10;
            assert(*b == 10);
            print(a[0]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_ref_of_empty_array() {
        let source = r#"
            let a: &[i64; 0] = &[];
            print(a.length);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_empty_dyn_array() {
        let source = r#"
            let a: &[i64] = &[];
            print(a.length);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_from_fixed_array() {
        let source = r#"
            fn make() -> &[i64] {
                box [1, 2, 3]
            }
            let a = make();
            print(a.length);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_from_fixed_array_repeat() {
        let source = r#"
            fn make() -> &[i64] {
                box [20; 5]
            }
            let a = make();
            print(a[2]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_from_fixed_array_from_closure() {
        let source = r#"
            let make = || -> &[i64] {
                box [1, 2, 3]
            };
            let a = make();
            print(a.length);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_from_fixed_array_repeat_from_closure() {
        let source = r#"
            let make = || -> &[i64] {
                box [20; 5]
            };
            let a = make();
            print(a[2]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_no_safepoints() {
        let source = r#"
            let a = 10;
            print(a);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_nested_heap_references() {
        let source = r#"
            struct Foo { bar: &Bar }
            struct Bar { baz: &[Baz] }
            struct Baz { n: &u64 }

            let f = Foo {
                bar: box Bar {
                    baz: box [
                        Baz { n: box 1 },
                        Baz { n: box 2 }
                    ]
                }
            };
            let safepoint = box 10;
            print(*f.bar.baz[0].n);
            print(*safepoint);
        "#;
        run_ok(source);
    }
    #[test]
    fn test_nested_heap_references_2() {
        let source = r#"
            struct Foo { bar: &Bar }
            struct Bar { baz: &[Baz] }
            struct Baz { n: &u64 }

            let b = box [
                Baz { n: box 1 },
                Baz { n: box 2 }
            ];
            print(*b[0].n);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_ref_in_stack_array() {
        let source = r#"
            let b = [box 1, box 2];
            assert(*b[0] == 1);
            assert(*b[1] == 2);
            
        "#;
        run_ok(source);
    }

    #[test]
    fn test_ref_in_heap_array() {
        let source = r#"
            let b = box [box 1, box 2];
            assert(*b[0] == 1);
            assert(*b[1] == 2);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_ref_in_heap_array_2() {
        let source = r#"
            let r = box 1;
            let b = box [r, r];
            assert(*b[0] == 1);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_in_struct() {
        let source = r#"
            struct Foo {
                a: &[i64]
            }

            let n = 3;
            let f = Foo { a: box [10; n] };
            print(f.a[0]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_in_heap_struct() {
        let source = r#"
            struct Foo {
                a: &[i64]
            }

            let n = 3;
            let f = box Foo { a: box [10; n] };
            print(f.a[0]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_dyn_array_of_refs_in_struct() {
        let source = r#"
            struct Foo {
                a: &[&i64]
            }

            let n = 3;
            let f = box Foo { a: box [box 10; n] };
            print(*f.a[0]);
        "#;
        run_ok(source);
    }

    #[test]
    fn test_ref_in_struct() {
        let source = r#"
            struct Foo {
                a: &i64
            }

            let f = box Foo { a: box 10 };
            print(*f.a);
        "#;
        run_ok(source);
    }
}
