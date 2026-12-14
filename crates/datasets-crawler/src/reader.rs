use std::{io, ops::Range, sync::Arc, time::Duration};

use bytes::Bytes;
use futures::{AsyncRead, AsyncReadExt, future::BoxFuture};
use parquet::{
    arrow::{
        arrow_reader::ArrowReaderOptions,
        async_reader::AsyncFileReader,
    },
    errors::ParquetError,
    file::metadata::{ParquetMetaData, ParquetMetaDataReader},
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

use super::{artifact::SourceArtifact, source::DatasetSource};

/// Presents an asynchronous artifact stream as a blocking [`io::Read`].
pub struct BlockingReader<'a, R> {
    /// Asynchronous stream being read.
    stream: R,
    /// Runtime used to drive the stream.
    runtime: Handle,
    /// Cancels a read that is waiting on the network.
    cancellation: &'a CancellationToken,
    /// Timeout length for waiting for bytes.
    stall_timeout: Duration,
}

impl<'a, R> BlockingReader<'a, R> {
    /// Wraps a stream using the runtime of the calling task.
    pub fn new(
        stream: R,
        cancellation: &'a CancellationToken,
        stall_timeout: Duration,
    ) -> Self {
        Self {
            stream,
            runtime: Handle::current(),
            cancellation,
            stall_timeout,
        }
    }
}

impl<R: AsyncRead + Unpin> io::Read for BlockingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Self {
            stream,
            runtime,
            cancellation,
            stall_timeout,
        } = self;

        runtime.block_on(async {
            tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    Err(io::Error::other("crawl cancelled"))
                }
                read = tokio::time::timeout(
                    *stall_timeout,
                    stream.read(buf),
                ) => {
                    read.unwrap_or_else(|_| {
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "artifact stream stalled",
                        ))
                    })
                }
            }
        })
    }
}

/// Provides ranged access to a remote artifact.
pub(crate) struct ArtifactReader<S> {
    /// Source providing the artifact.
    source: S,
    /// Repository containing the artifact.
    repository_id: String,
    /// Metadata identifying the artifact.
    artifact: SourceArtifact,
    /// Maximum time to wait for a range request.
    stall_timeout: Duration,
}

impl<S> ArtifactReader<S> {
    /// Creates a reader for the specified artifact.
    pub(crate) fn new(
        source: S,
        repository_id: String,
        artifact: SourceArtifact,
        stall_timeout: Duration,
    ) -> Self {
        Self {
            source,
            repository_id,
            artifact,
            stall_timeout,
        }
    }
}

impl<S: DatasetSource> AsyncFileReader for ArtifactReader<S> {
fn get_bytes(
    &mut self,
    range: Range<u64>,
) -> BoxFuture<'_, Result<Bytes, ParquetError>> {
    let request = self.source.read_artifact_range(
        &self.repository_id,
        &self.artifact,
        range,
    );

    Box::pin(async move {
        match tokio::time::timeout(self.stall_timeout, request).await {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(error)) => Err(ParquetError::General(error.to_string())),
            Err(_) => Err(ParquetError::General(
                "artifact range request stalled".to_owned(),
            )),
        }
    })
}

    fn get_metadata<'a>(
        &'a mut self,
        options: Option<&'a ArrowReaderOptions>,
    ) -> BoxFuture<'a, Result<Arc<ParquetMetaData>, ParquetError>> {
        let size = self.artifact.size_bytes;

        Box::pin(async move {
            let metadata = ParquetMetaDataReader::new()
                .with_arrow_reader_options(options)
                .load_and_finish(self, size)
                .await?;

            Ok(Arc::new(metadata))
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::missing_errors_doc, clippy::missing_panics_doc)]

    use std::io::Read;

    use futures::{TryStreamExt, io::Cursor, stream};

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reads_async_stream() -> io::Result<()> {
        let cancellation = CancellationToken::new();
        let stream = Cursor::new(b"hello".as_slice());

        let mut reader = BlockingReader::new(stream, &cancellation, Duration::from_secs(1));

        let mut output = Vec::new();

        tokio::task::block_in_place(|| reader.read_to_end(&mut output))?;

        assert_eq!(output, b"hello");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_cancelled_read() {
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let stream = Cursor::new(b"hello".as_slice());

        let mut reader = BlockingReader::new(stream, &cancellation, Duration::from_secs(1));

        let mut buffer = [0; 16];

        let result = tokio::task::block_in_place(|| reader.read(&mut buffer));

        assert!(result.is_err(), "cancelled reads should fail");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn times_out_stalled_stream() {
        let cancellation = CancellationToken::new();

        let stream = stream::pending::<io::Result<Vec<u8>>>().into_async_read();

        let mut reader = BlockingReader::new(stream, &cancellation, Duration::from_millis(20));

        let mut buffer = [0; 16];

        let result = tokio::task::block_in_place(|| reader.read(&mut buffer));

        assert_eq!(result.err().map(|error| error.kind()), Some(io::ErrorKind::TimedOut));
    }
}
