use std::{
    marker::PhantomData,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::Context;
use buffers::{ByteBuf, ByteBufOwned};
use librqbit_core::{
    lengths::{ChunkInfo, ValidPieceIndex},
    torrent_metainfo::ValidatedTorrentMetaV1Info,
};
use peer_binary_protocol::{DoubleBufHelper, Piece};
use sha1w::{ISha1, Sha1};
use tracing::{debug, trace, warn};

use crate::{
    file_info::FileInfo,
    storage::TorrentStorage,
    type_aliases::{BF, FileInfos, PeerHandle},
};

pub fn update_hash_from_file<Sha1: ISha1>(
    file_id: usize,
    file_info: &FileInfo,
    mut pos: u64,
    files: &dyn TorrentStorage,
    hash: &mut Sha1,
    buf: &mut [u8],
    mut bytes_to_read: usize,
) -> anyhow::Result<()> {
    let mut read = 0;
    while bytes_to_read > 0 {
        let chunk = std::cmp::min(buf.len(), bytes_to_read);
        if file_info.attrs.padding {
            buf[..chunk].fill(0);
        } else {
            files
                .pread_exact(file_id, pos, &mut buf[..chunk])
                .with_context(|| {
                    format!("failed reading chunk of size {chunk}, read so far {read}")
                })?;
        }
        bytes_to_read -= chunk;
        read += chunk;
        pos += chunk as u64;
        hash.update(&buf[..chunk]);
    }
    Ok(())
}

#[derive(Debug)]
pub struct InitialCheckPaused;

impl std::fmt::Display for InitialCheckPaused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("initial check paused")
    }
}

impl std::error::Error for InitialCheckPaused {}

pub(crate) struct FileOps<'a> {
    torrent: &'a ValidatedTorrentMetaV1Info<ByteBufOwned>,
    files: &'a dyn TorrentStorage,
    file_infos: &'a FileInfos,
    phantom_data: PhantomData<Sha1>,
}

impl<'a> FileOps<'a> {
    pub fn new(
        torrent: &'a ValidatedTorrentMetaV1Info<ByteBufOwned>,
        files: &'a dyn TorrentStorage,
        file_infos: &'a FileInfos,
    ) -> Self {
        Self {
            torrent,
            files,
            file_infos,
            phantom_data: PhantomData,
        }
    }

    // Returns the bitvector with pieces we have.
    pub fn initial_check(
        &self,
        progress: &AtomicU64,
        pause_requested: &AtomicBool,
    ) -> anyhow::Result<BF> {
        progress.store(0, Ordering::Relaxed);
        if self.torrent.info().v2.is_some() {
            let mut have = BF::from_boxed_slice(
                vec![0u8; self.torrent.lengths().piece_bitfield_bytes()].into(),
            );
            for piece in self.torrent.lengths().iter_piece_infos() {
                if pause_requested.load(Ordering::Relaxed) {
                    return Err(anyhow::Error::new(InitialCheckPaused));
                }
                let checked = self.check_piece(piece.piece_index);
                if let Err(error) = &checked
                    && matches!(
                        error.downcast_ref::<librqbit_core::v2::V2Error>(),
                        Some(librqbit_core::v2::V2Error::HybridHashMismatch)
                    )
                {
                    return Err(checked.unwrap_err());
                }
                if checked.unwrap_or(false) {
                    have.set(piece.piece_index.get() as usize, true);
                }
                progress.fetch_add(piece.len as u64, Ordering::Relaxed);
            }
            return Ok(have);
        }
        let mut have_pieces =
            BF::from_boxed_slice(vec![0u8; self.torrent.lengths().piece_bitfield_bytes()].into());
        let mut piece_files = Vec::<usize>::new();

        #[derive(Debug)]
        struct CurrentFile<'a> {
            index: usize,
            fi: &'a FileInfo,
            processed_bytes: u64,
            is_broken: bool,
        }
        impl CurrentFile<'_> {
            fn remaining(&self) -> u64 {
                self.fi.len - self.processed_bytes
            }
            fn mark_processed_bytes(&mut self, bytes: u64) {
                self.processed_bytes += bytes
            }
        }
        let mut file_iterator = self
            .file_infos
            .iter()
            .enumerate()
            .map(|(idx, fi)| CurrentFile {
                index: idx,
                fi,
                processed_bytes: 0,
                is_broken: false,
            });

        let mut current_file = file_iterator.next().context("empty input file list")?;

        let mut read_buffer = vec![0u8; 65536];

        for piece_info in self.torrent.lengths().iter_piece_infos() {
            if pause_requested.load(Ordering::Relaxed) {
                return Err(anyhow::Error::new(InitialCheckPaused));
            }

            piece_files.clear();
            let mut computed_hash = Sha1::new();
            let mut piece_remaining = piece_info.len as usize;
            let mut some_files_broken = false;
            progress.fetch_add(piece_info.len as u64, Ordering::Relaxed);

            while piece_remaining > 0 {
                let mut to_read_in_file: usize =
                    std::cmp::min(current_file.remaining(), piece_remaining as u64).try_into()?;

                // Keep changing the current file to next until we find a file that has greater than 0 length.
                while to_read_in_file == 0 {
                    current_file = file_iterator.next().context("broken torrent metadata")?;

                    to_read_in_file =
                        std::cmp::min(current_file.remaining(), piece_remaining as u64)
                            .try_into()?;
                }

                piece_files.push(current_file.index);

                let pos = current_file.processed_bytes;
                piece_remaining -= to_read_in_file;
                current_file.mark_processed_bytes(to_read_in_file as u64);

                if current_file.is_broken {
                    // no need to read.
                    continue;
                }

                if let Err(err) = update_hash_from_file(
                    current_file.index,
                    current_file.fi,
                    pos,
                    self.files,
                    &mut computed_hash,
                    &mut read_buffer,
                    to_read_in_file,
                ) {
                    debug!(
                        "error reading from file {} ({:?}) at {}: {:#}",
                        current_file.index, current_file.fi.relative_filename, pos, &err
                    );
                    current_file.is_broken = true;
                    some_files_broken = true;
                }
            }

            if some_files_broken {
                trace!(
                    "piece {} had errors, marking as needed",
                    piece_info.piece_index
                );
                continue;
            }

            if self
                .torrent
                .info()
                .compare_hash(piece_info.piece_index.get(), computed_hash.finish())
                .context("bug: either torrent info broken or we have a bug - piece index invalid")?
            {
                have_pieces.set(piece_info.piece_index.get() as usize, true);
            }
        }

        Ok(have_pieces)
    }

    pub fn check_piece(&self, piece_index: ValidPieceIndex) -> anyhow::Result<bool> {
        if cfg!(feature = "_disable_disk_write_net_benchmark") {
            return Ok(true);
        }

        if let Some(v2) = &self.torrent.info().v2 {
            let (file_idx, fi) = self
                .file_infos
                .iter()
                .enumerate()
                .find(|(_, fi)| fi.piece_range.contains(&piece_index.get()))
                .context("piece has no file")?;
            let start = self.torrent.lengths().piece_offset(piece_index) - fi.offset_in_torrent;
            let mut sha1 = Sha1::new();
            let verified = v2.verify_piece_reader(piece_index.get() as u64, |offset, buf| {
                self.files
                    .pread_exact(file_idx, start + offset, buf)
                    .map_err(std::io::Error::other)?;
                if v2.is_hybrid() {
                    sha1.update(buf);
                }
                Ok(())
            });
            match verified {
                Ok(()) => {}
                Err(librqbit_core::v2::V2Error::HashMismatch) => return Ok(false),
                Err(error) => return Err(error.into()),
            }
            if let Some(wire_length) = v2.hybrid_piece_size(piece_index.get() as u64) {
                let real_length = self.torrent.lengths().piece_length(piece_index);
                let mut padding = wire_length - real_length;
                let zeroes = [0u8; 16384];
                while padding > 0 {
                    let count = padding.min(zeroes.len() as u32);
                    sha1.update(&zeroes[..count as usize]);
                    padding -= count;
                }
                if self
                    .torrent
                    .info()
                    .compare_hash(piece_index.get(), sha1.finish())
                    != Some(true)
                {
                    return Err(librqbit_core::v2::V2Error::HybridHashMismatch.into());
                }
            }
            return Ok(true);
        }
        let mut h = Sha1::new();
        let piece_length = self.torrent.lengths().piece_length(piece_index);
        let mut absolute_offset = self.torrent.lengths().piece_offset(piece_index);
        let mut buf = vec![0u8; std::cmp::min(65536, piece_length as usize)];

        let mut piece_remaining_bytes = piece_length as usize;

        for (file_idx, fi) in self.file_infos.iter().enumerate() {
            let file_len = fi.len;
            if absolute_offset >= fi.offset_in_torrent + file_len
                || absolute_offset < fi.offset_in_torrent
            {
                continue;
            }
            let position = absolute_offset - fi.offset_in_torrent;
            let file_remaining_len = file_len - position;

            let to_read_in_file: usize =
                std::cmp::min(file_remaining_len, piece_remaining_bytes as u64).try_into()?;
            trace!(
                "piece={}, file_idx={}, seeking to {}",
                piece_index, file_idx, absolute_offset,
            );
            update_hash_from_file(
                file_idx,
                fi,
                position,
                self.files,
                &mut h,
                &mut buf,
                to_read_in_file,
            )
            .with_context(|| {
                format!(
                    "error reading {to_read_in_file} bytes, file_id: {file_idx} (\"{:?}\")",
                    fi.relative_filename
                )
            })?;

            piece_remaining_bytes -= to_read_in_file;

            if piece_remaining_bytes == 0 {
                break;
            }

            absolute_offset += to_read_in_file as u64;
        }

        match self
            .torrent
            .info()
            .compare_hash(piece_index.get(), h.finish())
        {
            Some(true) => {
                trace!("piece={} hash matches", piece_index);
                Ok(true)
            }
            Some(false) => {
                let piece_length = self.torrent.lengths().piece_length(piece_index);
                let absolute_offset = self.torrent.lengths().piece_offset(piece_index);
                warn!(
                    piece_length,
                    absolute_offset, "the piece={} hash does not match", piece_index
                );
                Ok(false)
            }
            None => {
                // this is probably a bug?
                warn!("compare_hash() did not find the piece");
                anyhow::bail!("compare_hash() did not find the piece");
            }
        }
    }

    pub fn serve_hashes(
        &self,
        request: &peer_binary_protocol::HashRequest,
        is_piece_have: impl Fn(ValidPieceIndex) -> bool,
    ) -> anyhow::Result<Vec<[u8; 32]>> {
        let v2 = self
            .torrent
            .info()
            .v2
            .as_ref()
            .context("not a v2 torrent")?;
        let piece_layer = (v2.piece_length() / librqbit_core::v2::BLOCK_LENGTH).ilog2();
        anyhow::ensure!(
            request.base_layer == 0 || request.base_layer == piece_layer,
            "only leaf and piece hash layers are served"
        );
        Ok(v2.serve_hashes(request, |file, offset, buf| {
            let requested_file = &v2.files()[file];
            // Identical roots may belong to several files. Any verified copy
            // can supply a block, even when the first copy is unselected.
            let available = v2
                .files()
                .iter()
                .enumerate()
                .find(|(_, candidate)| {
                    candidate.pieces_root() == requested_file.pieces_root()
                        && candidate.length() == requested_file.length()
                        && self
                            .torrent
                            .lengths()
                            .validate_piece_index(
                                (candidate.first_piece() + offset / v2.piece_length()) as u32,
                            )
                            .is_some_and(&is_piece_have)
                })
                .map(|(index, _)| index)
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, "hash data is not verified")
                })?;
            self.files
                .pread_exact(available, offset, buf)
                .map_err(std::io::Error::other)
        })?)
    }

    pub fn read_chunk(
        &self,
        who_sent: PeerHandle,
        chunk_info: &ChunkInfo,
        result_buf: &mut [u8],
    ) -> anyhow::Result<()> {
        if result_buf.len() < chunk_info.size as usize {
            anyhow::bail!("read_chunk(): not enough capacity in the provided buffer")
        }
        let mut absolute_offset = self.torrent.lengths().chunk_absolute_offset(chunk_info);
        let mut buf = &mut result_buf[..chunk_info.size as usize];
        // Only hybrid upload requests can span a BEP 47 alignment gap.
        // Unfilled bytes are virtual padding, never bytes from another file.
        buf.fill(0);

        for (file_idx, file_info) in self.file_infos.iter().enumerate() {
            let file_len = file_info.len;
            if absolute_offset >= file_info.offset_in_torrent + file_len
                || absolute_offset < file_info.offset_in_torrent
            {
                continue;
            }
            let position = absolute_offset - file_info.offset_in_torrent;
            let file_remaining_len = file_len - position;
            let to_read_in_file = std::cmp::min(file_remaining_len, buf.len() as u64).try_into()?;

            trace!(
                "piece={}, handle={}, file_idx={}, seeking to {}. To read chunk: {:?}",
                chunk_info.piece_index, who_sent, file_idx, absolute_offset, &chunk_info
            );
            if file_info.attrs.padding {
                buf[..to_read_in_file].fill(0);
            } else {
                self.files
                    .pread_exact(file_idx, position, &mut buf[..to_read_in_file])
                    .with_context(|| {
                        format!("error reading {file_idx} bytes, file_id: {to_read_in_file}")
                    })?;
            }

            buf = &mut buf[to_read_in_file..];

            if buf.is_empty() {
                break;
            }

            absolute_offset += to_read_in_file as u64;
        }

        Ok(())
    }

    pub fn write_chunk(
        &self,
        who_sent: PeerHandle,
        data: &Piece<ByteBuf<'a>>,
        chunk_info: &ChunkInfo,
    ) -> anyhow::Result<()> {
        let mut absolute_offset = self.torrent.lengths().chunk_absolute_offset(chunk_info);
        let mut data = DoubleBufHelper::new(data.data().0, data.data().1);

        for (file_idx, file_info) in self.file_infos.iter().enumerate() {
            let file_len = file_info.len;
            if absolute_offset >= file_info.offset_in_torrent + file_len
                || absolute_offset < file_info.offset_in_torrent
            {
                continue;
            }
            let position = absolute_offset - file_info.offset_in_torrent;

            let remaining_len = file_len - position;
            let to_write = std::cmp::min(data.len() as u64, remaining_len).try_into()?;

            trace!(
                "piece={}, chunk={:?}, handle={}, begin={}, file={}, writing {} bytes at {}",
                chunk_info.piece_index,
                chunk_info,
                who_sent,
                chunk_info.offset,
                file_idx,
                to_write,
                absolute_offset
            );
            let slices = data.as_ioslices(to_write);
            debug_assert_eq!(slices[0].len() + slices[1].len(), to_write);
            if !file_info.attrs.padding {
                let written = self
                    .files
                    .pwrite_all_vectored(file_idx, position, slices)
                    .with_context(|| {
                        format!(
                            "error writing to file {file_idx} (\"{:?}\")",
                            file_info.relative_filename
                        )
                    })?;
                debug_assert_eq!(written, to_write);
            }
            data.advance(to_write);
            if data.is_empty() {
                break;
            }

            absolute_offset += to_write as u64;
        }

        Ok(())
    }
}
