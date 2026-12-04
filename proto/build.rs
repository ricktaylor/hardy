use std::{
    collections::BTreeMap,
    env,
    error::Error,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use prost::Message;
use prost_types::{
    DescriptorProto, FieldDescriptorProto, FileDescriptorProto, FileDescriptorSet,
    field_descriptor_proto::{Label, Type},
};

/// The field names a message is redacted for, whole.
const SECRET_NAMES: &[&str] = &[
    "token",
    "secret",
    "key",
    "password",
    "passphrase",
    "credential",
];

/// The field name endings a message is redacted for.
///
/// A field named outside these lists is not redacted, so a new secret field
/// takes one of these endings: `session_token`, `api_key`, `shared_secret`.
const SECRET_SUFFIXES: &[&str] = &[
    "_token",
    "_secret",
    "_key",
    "_password",
    "_passphrase",
    "_credential",
];

/// The schemas, in the order the generated modules include them.
const SCHEMAS: &[&str] = &[
    "proto/application.proto",
    "proto/service.proto",
    "proto/cla.proto",
    "proto/routing.proto",
];

fn main() -> Result<(), Box<dyn Error>> {
    let out = PathBuf::from(env::var("OUT_DIR")?);

    // The descriptors say which messages carry a secret, which the code
    // generation below needs in order to skip the derived `Debug` of each.
    let descriptors = describe(&out)?;
    let secret_messages = descriptors
        .file
        .iter()
        .flat_map(|file| {
            let package = file.package().to_string();
            check_nested(file);
            file.message_type
                .iter()
                .filter(|message| carries_secret(message))
                .map(move |message| (package.clone(), message.clone()))
        })
        .collect::<Vec<_>>();

    // The shared package is generated on its own: the pass below maps
    // `hardy.common.v1` to the module that includes it and so emits nothing
    // for it.
    tonic_prost_build::configure()
        .bytes(".")
        .compile_protos(&["proto/common.proto"], &["proto"])?;

    // Each API is included in its own module, one level below the crate root,
    // so a generated relative path to another package would escape the crate.
    tonic_prost_build::configure()
        .bytes(".")
        .extern_path(".hardy.common.v1", "crate::common")
        .skip_debug(
            secret_messages
                .iter()
                .map(|(package, message)| format!(".{package}.{}", message.name())),
        )
        .compile_protos(SCHEMAS, &["proto"])?;

    write_debug_impls(&out, &secret_messages)
}

/// Compiles the schemas for their descriptors alone, into a directory whose
/// generated code nothing includes.
fn describe(out: &Path) -> Result<FileDescriptorSet, Box<dyn Error>> {
    let scratch = out.join("descriptors");
    fs::create_dir_all(&scratch)?;
    let path = scratch.join("api.bin");
    tonic_prost_build::configure()
        .out_dir(&scratch)
        .file_descriptor_set_path(&path)
        .compile_protos(SCHEMAS, &["proto"])?;
    Ok(FileDescriptorSet::decode(&*fs::read(&path)?)?)
}

/// Returns `true` if a field named `name` holds a secret.
fn is_secret(name: &str) -> bool {
    SECRET_NAMES.contains(&name) || SECRET_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

fn carries_secret(message: &DescriptorProto) -> bool {
    message.field.iter().any(|field| is_secret(field.name()))
}

/// Panics if `field` is a secret this script cannot redact by length.
///
/// A secret is printed as its length, so it must be a singular `bytes` or
/// `string` field.
fn check_shape(message: &DescriptorProto, field: &FieldDescriptorProto) {
    let name = field.name();
    assert!(
        matches!(field.r#type(), Type::Bytes | Type::String),
        "{}.{name} is a secret of a type this build script cannot redact by length",
        message.name()
    );
    assert!(
        field.label() != Label::Repeated && !field.proto3_optional(),
        "{}.{name} is a secret this build script cannot redact: it is not a singular field",
        message.name()
    );
}

/// Panics if a nested message of `file` carries a secret.
///
/// A nested message has no name this script can write an impl for.
fn check_nested(file: &FileDescriptorProto) {
    for message in &file.message_type {
        for nested in &message.nested_type {
            assert!(
                !carries_secret(nested),
                "{}.{} carries a secret and is nested, which this build script cannot redact",
                message.name(),
                nested.name()
            );
        }
    }
}

/// Writes one `<package>.debug.rs` per package, holding the `Debug` impls
/// the generated code skipped.
///
/// Each impl prints every field as it is and every secret as its length
/// alone, so a secret cannot reach a log through a message's `Debug`.
fn write_debug_impls(
    out: &Path,
    secret_messages: &[(String, DescriptorProto)],
) -> Result<(), Box<dyn Error>> {
    let mut packages: BTreeMap<&str, String> = BTreeMap::new();
    for (package, message) in secret_messages {
        let name = message.name();
        let body = packages.entry(package).or_default();
        writeln!(body, "impl core::fmt::Debug for {name} {{")?;
        writeln!(
            body,
            "    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {{"
        )?;
        writeln!(body, "        f.debug_struct(\"{name}\")")?;
        for field in fields_of(message) {
            match field {
                Field::Secret(name) => {
                    let ident = sanitize(&name);
                    writeln!(
                        body,
                        "            .field(\"{name}\", &format_args!(\"{{}} bytes\", \
                         self.{ident}.len()))"
                    )?;
                }
                Field::Plain(name) => {
                    let ident = sanitize(&name);
                    writeln!(body, "            .field(\"{name}\", &self.{ident})")?;
                }
            }
        }
        writeln!(body, "            .finish()")?;
        writeln!(body, "    }}\n}}")?;
    }
    for (package, body) in packages {
        fs::write(out.join(format!("{package}.debug.rs")), body)?;
    }
    Ok(())
}

enum Field {
    /// A field printed as its length alone.
    Secret(String),
    /// A plain field, or the single field a `oneof` becomes.
    Plain(String),
}

/// Returns the fields of `message` as the generated struct has them.
///
/// The members of a `oneof` are the one field it becomes, in the position of
/// its first member, and a `proto3` `optional`, which is a synthetic `oneof`,
/// stays itself.
fn fields_of(message: &DescriptorProto) -> Vec<Field> {
    let mut fields = Vec::new();
    let mut oneofs = Vec::new();
    for field in &message.field {
        match field.oneof_index {
            Some(index) if !field.proto3_optional() => {
                if oneofs.contains(&index) {
                    continue;
                }
                oneofs.push(index);
                let oneof = &message.oneof_decl[index as usize];
                fields.push(Field::Plain(oneof.name().to_string()));
            }
            _ if is_secret(field.name()) => {
                check_shape(message, field);
                fields.push(Field::Secret(field.name().to_string()));
            }
            _ => fields.push(Field::Plain(field.name().to_string())),
        }
    }
    fields
}

/// Returns the Rust identifier `prost` gives a field of this name.
fn sanitize(name: &str) -> String {
    assert!(
        !name.contains(|c: char| c.is_ascii_uppercase()),
        "{name} is not snake_case, so the generated name would differ from it"
    );
    if KEYWORDS.contains(&name) {
        format!("r#{name}")
    } else {
        name.to_string()
    }
}

/// The Rust keywords `prost` escapes a field name against.
const KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while",
];
