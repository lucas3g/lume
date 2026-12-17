//! Leitura de arquivos escolhidos pelo usuário para anexar a mensagens e projetos.

use crate::application::{
    ports::{FileLoader, FileSaver},
    AppError, AppResult,
};
use crate::domain::chat::{Attachment, AttachmentKind};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{fs, path::Path};

const MAX_TEXT_BYTES: u64 = 500 * 1024;
const MAX_BINARY_BYTES: u64 = 10 * 1024 * 1024;
/// A API não aceita PDFs com mais páginas que isso junto da mensagem.
const MAX_PDF_PAGES: usize = 100;
/// PDF cujas páginas não dá para contar: vai junto só se for pequeno.
const MAX_UNCOUNTED_PDF_BYTES: u64 = 3 * 1024 * 1024;

pub struct FsFileLoader;

/// Tipo do anexo pela extensão; o que não é imagem nem PDF é tratado como texto.
fn kind_of(path: &Path) -> (AttachmentKind, &'static str) {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match extension.as_str() {
        "png" => (AttachmentKind::Image, "image/png"),
        "jpg" | "jpeg" => (AttachmentKind::Image, "image/jpeg"),
        "gif" => (AttachmentKind::Image, "image/gif"),
        "webp" => (AttachmentKind::Image, "image/webp"),
        "pdf" => (AttachmentKind::Pdf, "application/pdf"),
        _ => (AttachmentKind::Text, "text/plain"),
    }
}

/// Páginas de um PDF, contadas pelos objetos `/Type /Page`; 0 quando estão comprimidas e não dá para contar.
fn pdf_pages(bytes: &[u8]) -> usize {
    let text = String::from_utf8_lossy(bytes);
    ["/Type /Page", "/Type/Page"]
        .iter()
        .map(|tag| text.match_indices(tag).filter(|(i, _)| text.as_bytes().get(i + tag.len()) != Some(&b's')).count())
        .sum()
}

impl FileLoader for FsFileLoader {
    fn load(&self, path: &str) -> AppResult<Attachment> {
        let file = Path::new(path);
        let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let fail = |reason: &str| AppError(format!("{name}: {reason}"));
        // Grande demais ou binário (planilha, documento...): vai só o caminho, e a IA lê o arquivo por partes.
        let reference = || Attachment { name: name.clone(), kind: AttachmentKind::Reference, media_type: String::new(), data: path.to_owned() };
        let size = fs::metadata(file).map_err(|_| fail("não foi possível abrir o arquivo."))?.len();
        let (kind, media_type) = kind_of(file);
        let limit = if kind == AttachmentKind::Text { MAX_TEXT_BYTES } else { MAX_BINARY_BYTES };
        if size > limit {
            return Ok(reference());
        }
        let bytes = fs::read(file).map_err(|_| fail("não foi possível ler o arquivo."))?;
        let data = match kind {
            AttachmentKind::Text => match String::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => return Ok(reference()),
            },
            AttachmentKind::Pdf => match pdf_pages(&bytes) {
                0 if size > MAX_UNCOUNTED_PDF_BYTES => return Ok(reference()),
                pages if pages > MAX_PDF_PAGES => return Ok(reference()),
                _ => STANDARD.encode(bytes),
            },
            _ => STANDARD.encode(bytes),
        };
        Ok(Attachment { name, kind, media_type: media_type.into(), data })
    }
}

impl FileSaver for FsFileLoader {
    fn save(&self, path: &str, content: &str) -> AppResult<()> {
        fs::write(path, content).map_err(|e| AppError(format!("Não foi possível salvar o arquivo: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_text_and_images_references_binary_and_rejects_missing_files() {
        let dir = std::env::temp_dir().join(format!("lume-files-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        fs::write(dir.join("nota.md"), "olá").unwrap();
        fs::write(dir.join("foto.PNG"), [0x89, b'P', b'N', b'G']).unwrap();
        fs::write(dir.join("dados.bin"), [0xff, 0xfe, 0x00]).unwrap();

        let text = FsFileLoader.load(&path("nota.md")).unwrap();
        assert_eq!((text.name.as_str(), text.kind, text.data.as_str()), ("nota.md", AttachmentKind::Text, "olá"));
        let image = FsFileLoader.load(&path("foto.PNG")).unwrap();
        assert_eq!((image.kind, image.media_type.as_str(), image.data.as_str()), (AttachmentKind::Image, "image/png", "iVBORw=="));
        let binary = FsFileLoader.load(&path("dados.bin")).unwrap();
        assert_eq!((binary.kind, binary.data), (AttachmentKind::Reference, path("dados.bin")));
        assert!(FsFileLoader.load(&path("nao-existe.txt")).is_err());

        FsFileLoader.save(&path("saida.html"), "<p>oi</p>").unwrap();
        assert_eq!(fs::read_to_string(dir.join("saida.html")).unwrap(), "<p>oi</p>");
        assert!(FsFileLoader.save(&path("pasta-inexistente/x.html"), "").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn large_files_and_long_pdfs_go_by_path() {
        let dir = std::env::temp_dir().join(format!("lume-files-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
        fs::write(dir.join("grande.csv"), "a,b\n".repeat(200_000)).unwrap();
        fs::write(dir.join("curto.pdf"), "%PDF /Type /Pages /Type /Page /Type/Page").unwrap();
        fs::write(dir.join("longo.pdf"), format!("%PDF {}", "/Type /Page ".repeat(101))).unwrap();

        assert_eq!(FsFileLoader.load(&path("grande.csv")).unwrap().kind, AttachmentKind::Reference);
        assert_eq!(FsFileLoader.load(&path("curto.pdf")).unwrap().kind, AttachmentKind::Pdf);
        let long = FsFileLoader.load(&path("longo.pdf")).unwrap();
        assert_eq!((long.kind, long.data), (AttachmentKind::Reference, path("longo.pdf")));
        fs::remove_dir_all(dir).unwrap();
    }
}
