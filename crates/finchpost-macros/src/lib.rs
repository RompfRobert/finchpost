//! `#[derive(Action)]`. Use it through `finchpost_proto`, which documents it.

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Expr, ExprLit, Fields, Lit, LitStr, Meta, Type};

/// DESIGN §8.
const TIERS: [&str; 5] = ["read", "organize", "draft", "send", "admin"];
/// `hello` is the transport's first message, `help` is clap's own subcommand.
const RESERVED: [&str; 2] = ["hello", "help"];

#[proc_macro_derive(Action, attributes(action))]
pub fn derive_action(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    expand(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(input: TokenStream) -> syn::Result<TokenStream> {
    let input: DeriveInput = syn::parse2(input)?;
    let ident = &input.ident;
    let fail = |message: &str| Err(syn::Error::new(ident.span(), message));
    let Data::Struct(data) = &input.data else {
        return fail("`Action` can only be derived for a struct");
    };
    let Fields::Named(fields) = &data.fields else {
        return fail("an action needs named fields, write `struct X {}`");
    };
    // Only the struct's attributes are read, so a `human_only` on a field would be lost.
    let mut on_fields = fields.named.iter().flat_map(|field| &field.attrs);
    if let Some(attr) = on_fields.find(|a| a.path().is_ident("action")) {
        let message = "`#[action(...)]` belongs on the struct, not on a field";
        return Err(syn::Error::new_spanned(attr, message));
    }
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return fail("an action cannot be generic");
    }

    let (mut name, mut tier, mut output) = (None, None, None::<Type>);
    let mut human_only = false;
    for attr in input.attrs.iter().filter(|a| a.path().is_ident("action")) {
        attr.parse_nested_meta(|meta| {
            let duplicate = |key: &str| Err(meta.error(format!("duplicate key `{key}`")));
            if meta.path.is_ident("name") {
                if name.is_some() {
                    return duplicate("name");
                }
                name = Some(check_name(meta.value()?.parse()?)?);
            } else if meta.path.is_ident("tier") {
                if tier.is_some() {
                    return duplicate("tier");
                }
                tier = Some(check_tier(meta.value()?.parse()?)?);
            } else if meta.path.is_ident("output") {
                if output.is_some() {
                    return duplicate("output");
                }
                output = Some(meta.value()?.parse()?);
            } else if meta.path.is_ident("human_only") {
                if human_only {
                    return duplicate("human_only");
                }
                human_only = true;
            } else {
                return Err(
                    meta.error("unknown key, expected `name`, `tier`, `output` or `human_only`")
                );
            }
            Ok(())
        })?;
    }

    let missing = |key: &str| {
        let message = format!("missing `{key}` in `#[action(...)]`");
        syn::Error::new(Span::call_site(), message)
    };
    let name = name.ok_or_else(|| missing("name"))?;
    let tier = tier.ok_or_else(|| missing("tier"))?;
    let output = output.ok_or_else(|| missing("output"))?;
    let Some(about) = about(&input) else {
        return fail("an action needs a doc comment, it is its help text");
    };

    Ok(quote! {
        impl ::finchpost_proto::Action for #ident {
            const META: ::finchpost_proto::ActionMeta = ::finchpost_proto::ActionMeta {
                name: #name,
                about: #about,
                tier: ::finchpost_proto::Tier::#tier,
                human_only: #human_only,
            };
            type Output = #output;
        }
    })
}

/// M0 knows one-word names only.
fn check_name(name: LitStr) -> syn::Result<LitStr> {
    let value = name.value();
    let one_word = value.starts_with(|c: char| c.is_ascii_lowercase())
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let message = if !one_word {
        format!("invalid action name `{value}`, expected one lowercase word: [a-z][a-z0-9]*")
    } else if RESERVED.contains(&value.as_str()) {
        format!("`{value}` is reserved")
    } else {
        return Ok(name);
    };
    Err(syn::Error::new(name.span(), message))
}

/// The variant of `Tier`.
fn check_tier(tier: LitStr) -> syn::Result<syn::Ident> {
    let value = tier.value();
    if !TIERS.contains(&value.as_str()) {
        let tiers = TIERS.join(", ");
        let message = format!("unknown tier `{value}`, expected one of: {tiers}");
        return Err(syn::Error::new(tier.span(), message));
    }
    let (first, rest) = value.split_at(1);
    Ok(format_ident!("{}{rest}", first.to_ascii_uppercase()))
}

/// The first paragraph of the doc comment, without its final period, as clap does it.
fn about(input: &DeriveInput) -> Option<String> {
    let lines = input.attrs.iter().filter_map(|attr| match &attr.meta {
        Meta::NameValue(meta) if meta.path.is_ident("doc") => match &meta.value {
            Expr::Lit(ExprLit {
                lit: Lit::Str(line),
                ..
            }) => Some(line.value()),
            _ => None,
        },
        _ => None,
    });
    let text = lines.collect::<Vec<_>>().join("\n");
    let paragraph = text.trim().lines().map(str::trim);
    let about = paragraph
        .take_while(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let about = match about.strip_suffix('.') {
        Some(rest) if !rest.ends_with('.') => rest,
        _ => &about,
    };
    (!about.is_empty()).then(|| about.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::quote;

    fn error(input: TokenStream) -> String {
        expand(input)
            .expect_err("expected a compile error")
            .to_string()
    }

    /// The error for `/// Ping.` on a struct with this inside `#[action(...)]`.
    fn attr_error(keys: TokenStream) -> String {
        error(quote! {
            /// Ping.
            #[action(#keys)]
            struct Ping {}
        })
    }

    #[test]
    fn a_complete_action_is_accepted() {
        let output = expand(quote! {
            /// Ping.
            ///
            /// More.
            #[action(name = "ping2", tier = "admin", output = a::Pong<u8>, human_only)]
            struct Ping {}
        })
        .unwrap()
        .to_string();
        for part in [
            "\"ping2\"",
            "\"Ping\"",
            "Tier :: Admin",
            "human_only : true",
            "a :: Pong < u8 >",
        ] {
            assert!(output.contains(part), "{part} not in {output}");
        }
        assert!(!output.contains("More"), "{output}");
    }

    #[test]
    fn missing_keys() {
        let msg = |key: &str| format!("missing `{key}` in `#[action(...)]`");
        assert_eq!(attr_error(quote!(tier = "read", output = P)), msg("name"));
        assert_eq!(attr_error(quote!(name = "a", output = P)), msg("tier"));
        assert_eq!(attr_error(quote!(name = "a", tier = "read")), msg("output"));
    }

    #[test]
    fn duplicate_keys() {
        for key in [
            quote!(name = "b"),
            quote!(tier = "read"),
            quote!(output = P),
        ] {
            let error = attr_error(quote!(name = "a", tier = "read", output = P, #key));
            assert!(error.starts_with("duplicate key"), "{error}");
        }
        assert_eq!(
            attr_error(quote!(human_only, human_only)),
            "duplicate key `human_only`"
        );
        // Also across two attributes.
        let across = error(quote! {
            /// Ping.
            #[action(name = "a", tier = "read", output = P)]
            #[action(name = "b")]
            struct Ping {}
        });
        assert_eq!(across, "duplicate key `name`");
    }

    #[test]
    fn unknown_key() {
        assert_eq!(
            attr_error(quote!(nme = "a")),
            "unknown key, expected `name`, `tier`, `output` or `human_only`"
        );
    }

    #[test]
    fn unknown_tier() {
        assert_eq!(
            attr_error(quote!(name = "a", tier = "root", output = P)),
            "unknown tier `root`, expected one of: read, organize, draft, send, admin"
        );
    }

    #[test]
    fn invalid_names() {
        for name in ["", "Ping", "1ping", "message.move", "a-b", "a_b", "a b"] {
            let error = attr_error(quote!(name = #name, tier = "read", output = P));
            assert!(error.starts_with("invalid action name"), "{name}: {error}");
        }
        for name in ["hello", "help"] {
            let error = attr_error(quote!(name = #name, tier = "read", output = P));
            assert_eq!(error, format!("`{name}` is reserved"));
        }
    }

    #[test]
    fn a_doc_comment_is_required() {
        let keys = quote!(name = "a", tier = "read", output = P);
        let msg = "an action needs a doc comment, it is its help text";
        assert_eq!(
            error(quote!(
                #[action(#keys)]
                struct Ping {}
            )),
            msg
        );
        let blank = quote!(
            ///
            #[action(#keys)]
            struct Ping {}
        );
        assert_eq!(error(blank), msg);
    }

    #[test]
    fn human_only_takes_no_value() {
        for flag in [
            quote!(human_only = false),
            quote!(human_only = true),
            quote!(human_only(false)),
        ] {
            attr_error(quote!(name = "a", tier = "read", output = P, #flag));
        }
        error(quote!(
            /// Ping.
            #[action]
            struct Ping {}
        ));
        let second = expand(quote!(
            /// Ping.
            #[action(name = "a", tier = "read", output = P)]
            #[action(human_only)]
            struct Ping {}
        ));
        assert!(second.unwrap().to_string().contains("human_only : true"));
    }

    /// Only the struct's attributes are read, so one on a field would be silently ignored.
    #[test]
    fn no_attribute_on_a_field() {
        let field = quote!(
            /// Ping.
            #[action(name = "a", tier = "read", output = P)]
            struct Ping {
                #[action(human_only)]
                id: u32,
            }
        );
        assert_eq!(
            error(field),
            "`#[action(...)]` belongs on the struct, not on a field"
        );
    }

    /// `struct Ping;` is sent as `null`, which the daemon reads as `{}` and cannot decode.
    #[test]
    fn named_fields_are_required() {
        for body in [quote!(;), quote!((u32);)] {
            let input = quote!(
                /// Ping.
                #[action(name = "a", tier = "read", output = P)]
                struct Ping #body
            );
            assert_eq!(
                error(input),
                "an action needs named fields, write `struct X {}`"
            );
        }
    }

    #[test]
    fn help_text_ends_as_clap_ends_it() {
        for (lines, about) in [
            (
                quote!(#[doc = " One"] #[doc = "   "] #[doc = " Two"]),
                "One",
            ),
            (quote!(#[doc = " Wait..."]), "Wait..."),
            (quote!(#[doc = " Done."]), "Done"),
        ] {
            let output = expand(quote!(
                #lines
                #[action(name = "a", tier = "read", output = P)]
                struct Ping {}
            ));
            let output = output.unwrap().to_string();
            assert!(output.contains(&format!("about : \"{about}\"")), "{output}");
        }
    }

    #[test]
    fn only_plain_structs() {
        let other = quote!(
            /// Ping.
            enum Ping {}
        );
        assert_eq!(error(other), "`Action` can only be derived for a struct");
        let generic = quote!(
            /// Ping.
            struct Ping<T> {
                t: T,
            }
        );
        assert_eq!(error(generic), "an action cannot be generic");
    }
}
