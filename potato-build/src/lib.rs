//! potato-build：proto3 解析与 potato gRPC 代码生成（build.rs 期调用）。
//!
//! 用法：
//! ```ignore
//! // build.rs
//! fn main() {
//!     potato_build::Builder::new()
//!         .add_proto("protos/greeter.proto")
//!         .compile()
//!         .unwrap();
//! }
//! // src 某处
//! pub mod pb { include!(concat!(env!("OUT_DIR"), "/potato_grpc.rs")); }
//! ```
//!
//! 生成代码只依赖 `potato`（grpc feature），不依赖 potato-build 本体。

mod ast;
mod codegen;
mod descriptor;
mod lexer;
mod parser;
mod resolve;
mod service;
mod transcoding;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// 构建/解析错误（Display 形态，build.rs 直接 panic 或 unwrap）。
#[derive(Debug, Clone)]
pub struct BuildError(pub String);

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BuildError {}

type BResult<T> = Result<T, BuildError>;

/// proto 编译器入口。收集 proto 文件（磁盘路径或内存内容），`compile()`
/// 把生成代码写入 `$OUT_DIR/potato_grpc.rs`。
pub struct Builder {
    /// (文件名, 内容)；None = 内容尚未读盘。
    files: BTreeMap<String, Option<String>>,
    disk_paths: Vec<PathBuf>,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    pub fn new() -> Self {
        Builder { files: BTreeMap::new(), disk_paths: Vec::new() }
    }

    /// 添加磁盘上的 proto 文件（import 按传入字符串原样匹配）。
    pub fn add_proto<P: AsRef<Path>>(mut self, path: P) -> Self {
        let p = path.as_ref();
        let name = normalize_proto_name(p);
        self.files.insert(name, None);
        self.disk_paths.push(p.to_path_buf());
        self
    }

    /// 添加内存 proto 内容（name 即 import 时使用的文件名，如
    /// `protos/demo.proto`）。
    pub fn add_proto_str(mut self, name: &str, content: &str) -> Self {
        self.files.insert(name.to_string(), Some(content.to_string()));
        self
    }

    /// 解析 + 生成，写入 `$OUT_DIR/potato_grpc.rs`，并为所有涉及文件
    /// 打 `cargo:rerun-if-changed`。
    pub fn compile(self) -> BResult<()> {
        let out_dir = std::env::var_os("OUT_DIR")
            .ok_or_else(|| BuildError("OUT_DIR not set; potato-build is meant to run inside build.rs".into()))?
            .to_string_lossy()
            .to_string();
        let code = self.generate_to_string()?;
        let out_path = Path::new(&out_dir).join("potato_grpc.rs");
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| BuildError(format!("failed to create {}: {e}", parent.display())))?;
        }
        std::fs::write(&out_path, code.as_bytes())
            .map_err(|e| BuildError(format!("failed to write {}: {e}", out_path.display())))?;
        Ok(())
    }

    /// 解析 + 生成，返回生成代码文本（测试/工具用，不落盘）。
    pub fn generate_to_string(mut self) -> BResult<String> {
        // 读盘
        let names: Vec<String> = self.files.keys().cloned().collect();
        for name in names {
            if self.files[&name].is_none() {
                let p = self
                    .disk_paths
                    .iter()
                    .find(|p| normalize_proto_name(p) == name)
                    .ok_or_else(|| BuildError(format!("internal: lost path for {name}")))?;
                let content = std::fs::read_to_string(p)
                    .map_err(|e| BuildError(format!("failed to read {}: {e}", p.display())))?;
                self.files.insert(name, Some(content));
            }
        }

        // import 闭包展开（well-known 七件套内建，其余必须在集合内）
        let mut queue: Vec<String> = self.files.keys().cloned().collect();
        let mut parsed: BTreeMap<String, ast::File> = BTreeMap::new();
        while let Some(name) = queue.pop() {
            if parsed.contains_key(&name) {
                continue;
            }
            let content = self
                .files
                .get(&name)
                .and_then(|c| c.clone())
                .ok_or_else(|| {
                    BuildError(format!(
                        "file '{name}' is imported but not added; call add_proto(\"{name}\") or add_proto_str with its content"
                    ))
                })?;
            let file = parser::parse_file(&name, &content).map_err(BuildError)?;
            for imp in &file.imports {
                if ast::is_well_known_file(imp) {
                    continue;
                }
                if !self.files.contains_key(imp) {
                    return Err(BuildError(format!(
                        "{name}: import '{imp}' not found; add it via add_proto/add_proto_str"
                    )));
                }
                queue.push(imp.clone());
            }
            parsed.insert(name.clone(), file);
        }

        let named_files: Vec<(String, ast::File)> = parsed.into_iter().collect();
        // 描述符产出需要「文件名 + AST 结构」与「resolve 后字段类型」两份
        // 信息：AST 克隆一份供描述符遍历，本体交给 resolve（文件都很小）
        let desc_src: Vec<(String, ast::File)> = named_files
            .iter()
            .map(|(n, f)| (n.clone(), f.clone()))
            .collect();
        let files: Vec<ast::File> = named_files.into_iter().map(|(_, f)| f).collect();
        let model = resolve::resolve(files).map_err(BuildError)?;
        let mut code = codegen::generate(&model);
        let descriptors = descriptor::build(&desc_src, &model)?;
        code.push_str(&descriptor::emit_statics(&descriptors));
        Ok(code)
    }
}

/// 归一化 proto 文件名：统一 `/` 分隔、剥 `./` 前缀。
fn normalize_proto_name(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let mut s = s.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}
