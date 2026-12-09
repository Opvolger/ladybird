/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Attributes for the Rust LibJS runtime.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{ItemFn, parse_macro_input, parse_quote};

/// The name of what `jit_abi` declares next to a function, which `jit_function_address!` checks for.
fn jit_abi_marker(function: &syn::Ident) -> syn::Ident {
    format_ident!("{}_has_jit_abi", function)
}

/// Marks an `extern "C"` function that JIT code calls, and gives it the calling convention JIT code calls with. JIT code
/// uses the System V calling convention on every x86-64 target, so on Windows, the function has that instead of the
/// platform's. Taking the address of a function erases its calling convention, so JIT code gets the address from
/// `jit_function_address!`, which only builds for functions with this attribute.
///
/// NB: This expands to both functions behind `cfg` attributes, since `cfg!` here would see the host and not the target.
#[proc_macro_attribute]
pub fn jit_abi(attributes: TokenStream, item: TokenStream) -> TokenStream {
    if !attributes.is_empty() {
        return syn::Error::new_spanned(TokenStream2::from(attributes), "jit_abi takes no arguments")
            .to_compile_error()
            .into();
    }
    let function = parse_macro_input!(item as ItemFn);
    let is_extern_c = function
        .sig
        .abi
        .as_ref()
        .and_then(|abi| abi.name.as_ref())
        .is_some_and(|name| name.value() == "C");
    if !is_extern_c {
        return syn::Error::new_spanned(&function.sig, "jit_abi only goes on extern \"C\" functions")
            .to_compile_error()
            .into();
    }
    let mut system_v_function = function.clone();
    system_v_function.sig.abi = Some(parse_quote!(extern "sysv64"));
    let visibility = &function.vis;
    let marker = jit_abi_marker(&function.sig.ident);
    let riscv64_entry = riscv64_entry(&function);
    quote! {
        #[cfg(all(target_arch = "x86_64", windows))]
        #system_v_function
        #[cfg(not(all(target_arch = "x86_64", windows)))]
        #function
        #[cfg(target_arch = "riscv64")]
        #riscv64_entry
        #[doc(hidden)]
        #[allow(dead_code, non_upper_case_globals)]
        #visibility const #marker: () = ();
    }
    .into()
}

/// The name of the function that JIT code calls `function` through on RISC-V (see `riscv64_entry()`).
fn riscv64_entry_name(function: &syn::Ident) -> syn::Ident {
    format_ident!("{}_riscv64_jit_entry", function)
}

/// The function that JIT code calls `function` through on RISC-V, which takes the `i32` and `u32` arguments as `u64`s
/// and cuts them down to their low halves. JIT code keeps 32-bit values zero-extended, as x86-64 and AArch64 do, but the
/// RISC-V calling convention has the caller sign-extend them, and the callee may rely on that.
fn riscv64_entry(function: &ItemFn) -> TokenStream2 {
    let name = &function.sig.ident;
    let entry = riscv64_entry_name(name);
    let mut parameters = Vec::new();
    let mut arguments = Vec::new();
    for (index, input) in function.sig.inputs.iter().enumerate() {
        let syn::FnArg::Typed(input) = input else {
            return syn::Error::new_spanned(input, "jit_abi does not go on methods").to_compile_error();
        };
        let argument = format_ident!("argument_{}", index);
        let ty = &input.ty;
        let width = match &**ty {
            syn::Type::Path(path) => path.path.get_ident().filter(|name| *name == "i32" || *name == "u32"),
            _ => None,
        };
        match width {
            Some(width) => {
                parameters.push(quote! { #argument: u64 });
                arguments.push(quote! { #argument as #width });
            }
            None => {
                parameters.push(quote! { #argument: #ty });
                arguments.push(quote! { #argument });
            }
        }
    }
    let output = &function.sig.output;
    let visibility = &function.vis;
    quote! {
        #[doc(hidden)]
        #[allow(unused_unsafe, clippy::cast_possible_truncation)]
        #visibility unsafe extern "C" fn #entry(#(#parameters),*) #output {
            unsafe { #name(#(#arguments),*) }
        }
    }
}

/// The address of a function that JIT code calls, as a `u64`, which only builds if the function has the `jit_abi`
/// attribute: `jit_function_address!(path::to::function)`. The path is the one the function is declared at, since the
/// check looks next to it.
#[proc_macro]
pub fn jit_function_address(input: TokenStream) -> TokenStream {
    let function = parse_macro_input!(input as syn::Path);
    let Some(last) = function.segments.last() else {
        return syn::Error::new_spanned(&function, "jit_function_address! takes the path of a function")
            .to_compile_error()
            .into();
    };
    let mut marker = function.clone();
    marker.segments.last_mut().expect("the path has a segment").ident = jit_abi_marker(&last.ident);
    let mut riscv64_entry = function.clone();
    riscv64_entry.segments.last_mut().expect("the path has a segment").ident = riscv64_entry_name(&last.ident);
    quote! {
        {
            const _: () = #marker;
            #[cfg(target_arch = "riscv64")]
            let address = #riscv64_entry as *const () as u64;
            #[cfg(not(target_arch = "riscv64"))]
            let address = #function as *const () as u64;
            address
        }
    }
    .into()
}
