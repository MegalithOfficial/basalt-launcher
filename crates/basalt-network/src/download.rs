use super::{Error, Network, retry_after};
use reqwest::{
    StatusCode,
    header::{CONTENT_RANGE, RANGE, RETRY_AFTER},
};
use sha1::{Digest, Sha1};
use std::{io::SeekFrom, time::Duration};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

/// The caller owns the destination and publishes the staged file only on success.
pub struct Artifact<'a> {
    pub url: &'a str,
    pub size: u64,
    pub sha1: &'a str,
}

impl Artifact<'_> {
    pub async fn matches(&self, file: &mut File) -> Result<bool, Error> {
        if file.metadata().await?.len() != self.size {
            return Ok(false);
        }
        file.rewind().await?;
        let mut hasher = Sha1::new();
        let mut buffer = vec![0; 128 * 1024];
        loop {
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(self.sha1))
    }
}

impl Network {
    /// Packwiz does not declare a byte length. Retry from zero and leave
    /// verification and publication to the owner of the staging directory.
    pub async fn download_fresh(
        &self,
        url: &str,
        file: &mut File,
        limit: u64,
    ) -> Result<(), Error> {
        self.fresh(url, file, limit, None, |_| {}).await
    }

    pub async fn download_java(
        &self,
        url: &str,
        file: &mut File,
        size: u64,
        endpoints: &basalt_core::Endpoints,
        report: impl FnMut(u64),
    ) -> Result<(), Error> {
        self.fresh(url, file, size, Some(endpoints), report).await
    }

    async fn fresh(
        &self,
        url: &str,
        file: &mut File,
        limit: u64,
        java: Option<&basalt_core::Endpoints>,
        mut report: impl FnMut(u64),
    ) -> Result<(), Error> {
        self.retry(async |delay| {
            let _slot = self.permit().await;
            let mut response = self.client_for(url).await?.get(url).send().await?;
            if matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308)
                && let Some(endpoints) = java
            {
                let target = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|location| endpoints.java_redirect(url, location))
                    .ok_or(Error::Status(response.status()))?;
                drop(response);
                response = self
                    .client_for(target.as_str())
                    .await?
                    .get(target)
                    .send()
                    .await?;
            }
            if response.status() != StatusCode::OK {
                *delay = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(retry_after);
                return Err(Error::Status(response.status()));
            }
            if response.content_length().is_some_and(|n| n > limit) {
                return Err(Error::FileTooLarge(limit));
            }
            reset(file).await?;
            let mut remaining = limit;
            while let Some(chunk) = response.chunk().await? {
                remaining = remaining
                    .checked_sub(chunk.len() as u64)
                    .ok_or(Error::FileTooLarge(limit))?;
                file.write_all(&chunk).await?;
                report(limit - remaining);
            }
            file.flush().await?;
            if java.is_some() && remaining != 0 {
                return Err(Error::Integrity);
            }
            Ok(())
        })
        .await
    }

    pub async fn download(
        &self,
        spec: &Artifact<'_>,
        partial: &mut File,
        mut progress: impl FnMut(u64),
    ) -> Result<(), Error> {
        if spec.size == 0
            || spec.sha1.len() != 40
            || !spec.sha1.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::Integrity);
        }
        self.retry(async |delay| self.transfer(spec, partial, &mut progress, delay).await)
            .await
    }

    async fn transfer(
        &self,
        spec: &Artifact<'_>,
        file: &mut File,
        progress: &mut impl FnMut(u64),
        delay: &mut Option<Duration>,
    ) -> Result<(), Error> {
        let mut offset = file.seek(SeekFrom::End(0)).await?;
        if offset >= spec.size {
            if spec.matches(file).await? {
                file.sync_all().await?;
                progress(spec.size);
                return Ok(());
            }
            reset(file).await?;
            offset = 0;
        }
        let slot = self.permit().await;
        let mut request = self.client_for(spec.url).await?.get(spec.url);
        if offset != 0 {
            request = request.header(RANGE, format!("bytes={offset}-"));
        }
        let mut response = request.send().await?;
        match response.status() {
            StatusCode::OK => {
                offset = 0;
            }
            StatusCode::PARTIAL_CONTENT => {
                let expected = format!("bytes {offset}-{}/{}", spec.size - 1, spec.size);
                if response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    != Some(&expected)
                {
                    if offset == 0 {
                        return Err(Error::Range);
                    }
                    reset(file).await?;
                    return Err(Error::Integrity);
                }
            }
            StatusCode::RANGE_NOT_SATISFIABLE if offset > 0 => {
                reset(file).await?;
                return Err(Error::Integrity);
            }
            status => {
                *delay = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(retry_after);
                return Err(Error::Status(status));
            }
        }
        if response
            .content_length()
            .is_some_and(|size| size != spec.size - offset)
        {
            if offset > 0 {
                reset(file).await?;
            }
            return Err(Error::Integrity);
        }
        if offset == 0 {
            reset(file).await?;
        }
        progress(offset);
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() as u64 > spec.size - offset {
                reset(file).await?;
                return Err(Error::Integrity);
            }
            file.write_all(&chunk).await?;
            offset += chunk.len() as u64;
            if offset < spec.size {
                progress(offset);
            }
        }
        file.flush().await?;
        drop(slot);
        if offset != spec.size {
            return Err(Error::Integrity);
        }
        if !spec.matches(file).await? {
            reset(file).await?;
            return Err(Error::Integrity);
        }
        file.sync_all().await?;
        progress(spec.size);
        Ok(())
    }
}

async fn reset(file: &mut File) -> std::io::Result<()> {
    file.set_len(0).await?;
    file.rewind().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    const FULL: &str = "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef";
    const REST: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef";

    async fn exercise(initial: &[u8], replies: &'static [(&'static str, bool)]) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/jar", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (reply, resume) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                let headers = String::from_utf8(request).unwrap().to_lowercase();
                assert_eq!(headers.contains("range: bytes=3-"), *resume);
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let net = Network::with_client(reqwest::Client::builder().no_proxy().build().unwrap());
        let mut file = File::from_std(tempfile::tempfile().unwrap());
        file.write_all(initial).await.unwrap();
        file.flush().await.unwrap();
        let spec = Artifact {
            url: &url,
            size: 6,
            sha1: "1f8ac10f23c5b5bc1167bda84b833e5c057a77d2",
        };
        let mut progress = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            net.download(&spec, &mut file, |n| progress.push(n)),
        )
        .await
        .unwrap()
        .unwrap();
        server.await.unwrap();
        assert!(
            net.starts.lock().await.is_empty(),
            "file transfers consumed the metadata quota"
        );
        assert_eq!(progress.last(), Some(&6));
        assert_eq!(progress.iter().filter(|&&n| n == 6).count(), 1);
        assert!(spec.matches(&mut file).await.unwrap());
    }

    #[tokio::test]
    async fn resumes_saved_partial_or_restarts_when_range_is_ignored() {
        exercise(b"abc", &[(REST, true)]).await;
        exercise(b"abc", &[(FULL, true)]).await;
    }

    #[tokio::test]
    async fn recovers_interrupted_body_and_invalid_range() {
        exercise(
            b"",
            &[
                ("HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc", false),
                (REST, true),
            ],
        )
        .await;
        const WRONG_START: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-5/6\r\nContent-Length: 4\r\n\r\ncdef";
        const WRONG_SIZE: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 2\r\n\r\nde";
        const REJECTED: &str = "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n";
        exercise(b"abc", &[(WRONG_START, true), (FULL, false)]).await;
        exercise(b"abc", &[(WRONG_SIZE, true), (FULL, false)]).await;
        exercise(b"abc", &[(REJECTED, true), (FULL, false)]).await;
    }

    #[tokio::test]
    async fn discards_corrupt_bytes_and_accepts_a_verified_partial_without_http() {
        exercise(b"abcdef", &[]).await;
        exercise(b"BAD", &[(REST, true), (FULL, false)]).await;
        exercise(b"too-long", &[(FULL, false)]).await;
    }

    #[tokio::test]
    async fn fresh_download_bounds_both_chunked_and_declared_bodies() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n",
                REST,
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(stream.read_u8().await.unwrap());
                }
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let net = Network::new().unwrap();
        let mut file = File::from_std(tempfile::tempfile().unwrap());
        for _ in 0..2 {
            assert!(matches!(
                net.download_fresh(&url, &mut file, 4).await,
                Err(Error::FileTooLarge(4))
            ));
            file.flush().await.unwrap();
            assert!(file.metadata().await.unwrap().len() <= 4);
        }
        assert!(matches!(
            net.download_fresh(&url, &mut file, 4).await,
            Err(Error::Status(StatusCode::PARTIAL_CONTENT))
        ));
        server.await.unwrap();
    }
}
