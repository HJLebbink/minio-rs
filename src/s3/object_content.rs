// MinIO Rust Library for Amazon S3 Compatible Cloud Storage
// Copyright 2023 MinIO, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::s3::segmented_bytes::SegmentedBytes;
use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream, StreamExt};
use std::path::PathBuf;
use std::{path::Path, pin::Pin};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

#[cfg(test)]
use quickcheck::Arbitrary;

type IoResult<T> = core::result::Result<T, std::io::Error>;

/// Largest read issued when uploading a file, and so the largest piece the
/// upload stream yields.
///
/// A piece at least as large as the aws-chunked chunk size lets
/// [`RechunkingStream`](crate::s3::aws_chunked::RechunkingStream) slice whole
/// chunks out of it by reference instead of copying them into an accumulator.
/// Each read is one dispatch to the blocking pool, so the size also fixes how
/// many of those a file upload costs.
const MAX_FILE_READ_SIZE: u64 = 1024 * 1024;

/// Smallest read issued when uploading a file.
///
/// A file is read with a buffer no larger than the file itself, so uploading
/// many small files does not hold a megabyte per file. The floor keeps the read
/// size sane for a file that grows past the size its metadata reported.
const MIN_FILE_READ_SIZE: u64 = 16 * 1024;

/// Write buffer used when saving downloaded content to a file.
///
/// A download stream yields whatever pieces the HTTP layer produced, often far
/// smaller than a disk write should be. Buffering coalesces them. A piece at
/// least this large bypasses the buffer and is written straight through, so
/// large pieces are not copied.
const FILE_WRITE_BUFFER_SIZE: usize = 1024 * 1024;

// region: Size

#[derive(Debug, Clone, PartialEq, Eq, Copy, Default)]
pub enum Size {
    Known(u64),
    #[default]
    Unknown,
}

impl Size {
    /// Returns `true` if the size is known and `false` otherwise.
    pub fn is_known(&self) -> bool {
        matches!(self, Size::Known(_))
    }

    /// Returns `true` if the size is unknown and `false` otherwise.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Size::Unknown)
    }

    /// Returns the size if known, otherwise returns `None`.
    pub fn value(&self) -> Option<u64> {
        match self {
            Size::Known(v) => Some(*v),
            Size::Unknown => None,
        }
    }
}

impl From<Option<u64>> for Size {
    fn from(value: Option<u64>) -> Self {
        match value {
            Some(v) => Size::Known(v),
            None => Size::Unknown,
        }
    }
}

impl From<u64> for Size {
    fn from(value: u64) -> Self {
        Size::Known(value)
    }
}

#[cfg(test)]
impl Arbitrary for Size {
    fn arbitrary(g: &mut quickcheck::Gen) -> Self {
        if bool::arbitrary(g) {
            Size::Known(u64::arbitrary(g))
        } else {
            Size::Unknown
        }
    }
}
// endregion: Size

/// Object content that can be uploaded or downloaded.
///
/// Can be constructed from a stream of `Bytes`, a file path, or a `Bytes` object.
pub struct ObjectContent(ObjectContentInner);

enum ObjectContentInner {
    Stream(Pin<Box<dyn Stream<Item = IoResult<Bytes>> + Send>>, Size),
    FilePath(PathBuf),
    Bytes(SegmentedBytes),
}

impl From<Bytes> for ObjectContent {
    fn from(value: Bytes) -> Self {
        ObjectContent(ObjectContentInner::Bytes(SegmentedBytes::from(value)))
    }
}

impl From<String> for ObjectContent {
    fn from(value: String) -> Self {
        ObjectContent(ObjectContentInner::Bytes(SegmentedBytes::from(
            Bytes::from(value),
        )))
    }
}

impl From<Vec<u8>> for ObjectContent {
    fn from(value: Vec<u8>) -> Self {
        ObjectContent(ObjectContentInner::Bytes(SegmentedBytes::from(
            Bytes::from(value),
        )))
    }
}

impl From<&'static [u8]> for ObjectContent {
    fn from(value: &'static [u8]) -> Self {
        ObjectContent(ObjectContentInner::Bytes(SegmentedBytes::from(
            Bytes::from(value),
        )))
    }
}

impl From<&'static str> for ObjectContent {
    fn from(value: &'static str) -> Self {
        ObjectContent(ObjectContentInner::Bytes(SegmentedBytes::from(
            Bytes::from(value),
        )))
    }
}

impl From<&Path> for ObjectContent {
    fn from(value: &Path) -> Self {
        ObjectContent(ObjectContentInner::FilePath(value.to_path_buf()))
    }
}

impl Default for ObjectContent {
    fn default() -> Self {
        ObjectContent(ObjectContentInner::Bytes(SegmentedBytes::new()))
    }
}

impl ObjectContent {
    /// Create a new `ObjectContent` from a stream of `Bytes`.
    pub fn new_from_stream(
        r: impl Stream<Item = IoResult<Bytes>> + Send + 'static,
        size: impl Into<Size>,
    ) -> Self {
        let r = Box::pin(r);
        ObjectContent(ObjectContentInner::Stream(r, size.into()))
    }

    pub async fn to_stream(
        self,
    ) -> IoResult<(Pin<Box<dyn Stream<Item = IoResult<Bytes>> + Send>>, Size)> {
        match self.0 {
            ObjectContentInner::Stream(r, size) => Ok((r, size)),

            ObjectContentInner::FilePath(path) => {
                let mut file = tokio::fs::File::open(&path).await?;
                let metadata = file.metadata().await?;
                let size = metadata.len();
                let read_size = size.clamp(MIN_FILE_READ_SIZE, MAX_FILE_READ_SIZE) as usize;

                // Each read fills spare capacity that no `Bytes` refers to yet, and
                // `split` hands that filled part over without copying it.
                let stream = async_stream::try_stream! {
                    let mut buf = BytesMut::with_capacity(read_size);
                    loop {
                        buf.reserve(read_size);
                        if file.read_buf(&mut buf).await? == 0 {
                            break;
                        }
                        yield buf.split().freeze();
                    }
                };

                Ok((Box::pin(stream), Some(size).into()))
            }

            ObjectContentInner::Bytes(sb) => {
                let k = sb.len();
                let r = Box::pin(stream::iter(sb.into_iter().map(Ok)));
                Ok((r, Some(k as u64).into()))
            }
        }
    }

    #[allow(clippy::wrong_self_convention)]
    pub(crate) async fn to_content_stream(self) -> IoResult<ContentStream> {
        let (r, size) = self.to_stream().await?;
        Ok(ContentStream::new(r, size))
    }

    /// Load the content into memory and return a `SegmentedBytes` object.
    pub async fn to_segmented_bytes(self) -> IoResult<SegmentedBytes> {
        let mut segmented_bytes = SegmentedBytes::new();
        let (mut r, _) = self.to_stream().await?;
        while let Some(bytes) = r.next().await {
            let bytes = bytes?;
            if bytes.is_empty() {
                break;
            }
            segmented_bytes.append(bytes);
        }
        Ok(segmented_bytes)
    }

    /// Write the content to a file. This function will return the total number
    /// of bytes written to the file. It first writes the content to a temporary
    /// file and then renames the temporary file to the final file path. The
    /// temporary file will be located in the same directory as the final file
    /// path.
    ///
    /// If the file already exists, it will be replaced. If the parent directory
    /// does not exist, an attempt to create it will be made.
    pub async fn to_file(self, file_path: &Path) -> IoResult<u64> {
        if is_dir(file_path).await {
            return Err(std::io::Error::other("path is a directory"));
        }
        let parent_dir = file_path.parent().ok_or(std::io::Error::other(format!(
            "path {file_path:?} does not have a parent directory"
        )))?;
        if !is_dir(parent_dir).await {
            tokio::fs::create_dir_all(parent_dir).await?;
        }
        let file_name = file_path.file_name().ok_or(std::io::Error::other(
            "could not get filename-component of path",
        ))?;
        let mut tmp_file_name = file_name.to_os_string();
        tmp_file_name.push(format!("_{}", Uuid::new_v4().to_string().replace('-', "_")));
        let tmp_file_path = parent_dir.join(tmp_file_name);

        let mut total_bytes_written = 0;
        let mut fp = tokio::io::BufWriter::with_capacity(
            FILE_WRITE_BUFFER_SIZE,
            tokio::fs::OpenOptions::new()
                .write(true)
                .create(true) // Ensures that the file will be created if it does not already exist
                .truncate(true) // Clears the contents (truncates the file size to 0) before writing
                .open(&tmp_file_path)
                .await?,
        );
        let (mut r, _) = self.to_stream().await?;
        while let Some(bytes) = r.next().await {
            let bytes = bytes?;
            if bytes.is_empty() {
                break;
            }
            total_bytes_written += bytes.len() as u64;
            fp.write_all(&bytes).await?;
        }
        fp.flush().await?;
        tokio::fs::rename(&tmp_file_path, file_path).await?;
        Ok(total_bytes_written)
    }
}

/// Reports whether `path` exists and is a directory. A path whose metadata cannot
/// be read is reported as not a directory.
async fn is_dir(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

pub struct ContentStream {
    r: Pin<Box<dyn Stream<Item = IoResult<Bytes>> + Send>>,
    extra: Option<Bytes>,
    size: Size,
}

impl Default for ContentStream {
    fn default() -> Self {
        ContentStream::empty()
    }
}

impl ContentStream {
    pub fn new(
        r: impl Stream<Item = IoResult<Bytes>> + Send + 'static,
        size: impl Into<Size>,
    ) -> Self {
        let r = Box::pin(r);
        Self {
            r,
            extra: None,
            size: size.into(),
        }
    }

    pub fn empty() -> Self {
        Self {
            r: Box::pin(stream::iter(vec![])),
            extra: None,
            size: Some(0).into(),
        }
    }

    pub fn get_size(&self) -> Size {
        self.size
    }

    // Read as many bytes as possible up to `n` and return a `SegmentedBytes`
    // object.
    pub async fn read_upto(&mut self, n: usize) -> IoResult<SegmentedBytes> {
        let mut segmented_bytes = SegmentedBytes::new();
        let mut remaining = n;
        if let Some(extra) = self.extra.take() {
            let len = extra.len();
            if len <= remaining {
                segmented_bytes.append(extra);
                remaining -= len;
            } else {
                segmented_bytes.append(extra.slice(0..remaining));
                self.extra = Some(extra.slice(remaining..));
                return Ok(segmented_bytes);
            }
        }
        while remaining > 0 {
            let bytes = self.r.next().await;
            if bytes.is_none() {
                break;
            }
            let bytes = bytes.unwrap()?;
            let len = bytes.len();
            if len == 0 {
                break;
            }
            if len <= remaining {
                segmented_bytes.append(bytes);
                remaining -= len;
            } else {
                segmented_bytes.append(bytes.slice(0..remaining));
                self.extra = Some(bytes.slice(remaining..));
                break;
            }
        }
        Ok(segmented_bytes)
    }
}

#[cfg(test)]
mod file_upload_stream_tests {
    use super::*;
    use crate::s3::aws_chunked::default_chunk_size;

    fn temp_path(suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("minio-rs-{}-{suffix}", Uuid::new_v4()))
    }

    /// Writes `content` to a temporary file and returns the pieces the upload
    /// stream yields for it, together with the size it reports.
    async fn upload_pieces(content: &[u8]) -> (Vec<Bytes>, Size) {
        let path = temp_path("upload.bin");
        tokio::fs::write(&path, content).await.unwrap();

        let (mut stream, size) = ObjectContent::from(path.as_path())
            .to_stream()
            .await
            .unwrap();
        let mut pieces = Vec::new();
        while let Some(piece) = stream.next().await {
            pieces.push(piece.unwrap());
        }

        tokio::fs::remove_file(&path).await.unwrap();
        (pieces, size)
    }

    #[tokio::test]
    async fn yields_the_file_contents_in_order() {
        for len in [
            0,
            1,
            MIN_FILE_READ_SIZE as usize - 1,
            MAX_FILE_READ_SIZE as usize,
            MAX_FILE_READ_SIZE as usize + 12_345,
        ] {
            let content: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let (pieces, size) = upload_pieces(&content).await;

            assert_eq!(size, Size::Known(len as u64), "size for {len} bytes");
            assert!(
                pieces.iter().all(|p| !p.is_empty()),
                "an empty piece stalls the rechunker's progress"
            );
            let joined: Vec<u8> = pieces.iter().flat_map(|p| p.iter().copied()).collect();
            assert_eq!(joined, content, "contents for {len} bytes");
        }
    }

    /// A piece shorter than the aws-chunked chunk size forces
    /// `RechunkingStream` to copy it into its accumulator, so every piece but
    /// the last must cover a whole chunk.
    #[tokio::test]
    async fn pieces_of_a_large_file_cover_whole_chunks() {
        let len = 4 * MAX_FILE_READ_SIZE as usize + 1;
        let content = vec![7u8; len];

        let (pieces, _) = upload_pieces(&content).await;

        assert!(
            pieces.len() > 1,
            "expected more than one piece for {len} bytes"
        );
        for (i, piece) in pieces[..pieces.len() - 1].iter().enumerate() {
            assert!(
                piece.len() >= default_chunk_size(),
                "piece {i} of {} bytes is shorter than a chunk",
                piece.len()
            );
        }
    }

    /// A small file must not hold a full read buffer for the whole upload, so it
    /// is read in one piece sized to the file.
    #[tokio::test]
    async fn a_small_file_is_read_in_one_piece() {
        let content = vec![3u8; 1024];

        let (pieces, _) = upload_pieces(&content).await;

        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].len(), 1024);
    }
}

#[cfg(test)]
mod to_file_tests {
    use super::*;

    fn temp_path(suffix: &str) -> PathBuf {
        std::env::temp_dir().join(format!("minio-rs-{}-{suffix}", Uuid::new_v4()))
    }

    #[tokio::test]
    async fn writes_to_a_path_that_does_not_exist() {
        let path = temp_path("new.txt");

        let written = ObjectContent::from("hello, world")
            .to_file(&path)
            .await
            .expect("writing to a path that does not exist must succeed");

        assert_eq!(written, 12);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"hello, world");
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn creates_missing_parent_directories() {
        let root = temp_path("nested");
        let path = root.join("a").join("b").join("out.txt");

        let written = ObjectContent::from("nested").to_file(&path).await.unwrap();

        assert_eq!(written, 6);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"nested");
        tokio::fs::remove_dir_all(&root).await.unwrap();
    }

    #[tokio::test]
    async fn rejects_a_path_that_is_a_directory() {
        let dir = temp_path("adir");
        tokio::fs::create_dir_all(&dir).await.unwrap();

        let err = ObjectContent::from("x").to_file(&dir).await.unwrap_err();

        assert!(err.to_string().contains("path is a directory"), "{err}");
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn replaces_an_existing_file() {
        let path = temp_path("replace.txt");
        tokio::fs::write(&path, b"stale contents").await.unwrap();

        let written = ObjectContent::from("new").to_file(&path).await.unwrap();

        assert_eq!(written, 3);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"new");
        tokio::fs::remove_file(&path).await.unwrap();
    }

    /// The write buffer must not drop or reorder anything, so content larger
    /// than the buffer, delivered in pieces smaller than it, must land intact.
    #[tokio::test]
    async fn writes_content_larger_than_the_write_buffer() {
        let path = temp_path("large.bin");
        let piece_len = 4096;
        let piece_count = 2 * FILE_WRITE_BUFFER_SIZE / piece_len + 3;
        let pieces: Vec<Bytes> = (0..piece_count)
            .map(|i| Bytes::from(vec![(i % 251) as u8; piece_len]))
            .collect();
        let expected: Vec<u8> = pieces.iter().flat_map(|p| p.iter().copied()).collect();
        let content = ObjectContent::new_from_stream(
            stream::iter(pieces.into_iter().map(Ok)),
            expected.len() as u64,
        );

        let written = content.to_file(&path).await.unwrap();

        assert_eq!(written, expected.len() as u64);
        assert_eq!(tokio::fs::read(&path).await.unwrap(), expected);
        tokio::fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn leaves_no_temporary_file_behind() {
        let dir = temp_path("tmpcheck");
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("out.txt");

        ObjectContent::from("data").to_file(&path).await.unwrap();

        let mut names = Vec::new();
        let mut entries = tokio::fs::read_dir(&dir).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        assert_eq!(names, vec!["out.txt".to_string()]);
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }
}
