//! Async `FileStore` trait and `noxa_store::Store` implementation.

use noxa_store::FileRecord;

use crate::authorization::BoxFuture;
use crate::error::Error;

/// Subset of the database store needed by the file-transfer server.
/// Implemented directly for [`noxa_store::Store`].
pub trait FileStore: Send + Sync + 'static {
    fn add_file<'a>(&'a self, rec: FileRecord) -> BoxFuture<'a, Result<(), Error>>;

    fn get_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<FileRecord, Error>>;

    fn list_files<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>>;

    fn list_file_folders<'a>(
        &'a self,
        channel_id: i64,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>>;

    fn list_file_versions<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        base_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>>;

    fn rename_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>>;

    #[allow(clippy::too_many_arguments)]
    fn move_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_channel_id: i64,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>>;

    fn delete_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>>;

    fn find_file_by_sha<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        excl_folder: &'a str,
        excl_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<FileRecord>, Error>>;

    fn channel_file_usage<'a>(&'a self, channel_id: i64) -> BoxFuture<'a, Result<i64, Error>>;

    fn uploader_file_usage<'a>(&'a self, uploader: &'a str) -> BoxFuture<'a, Result<i64, Error>>;

    fn file_content_usage<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
    ) -> BoxFuture<'a, Result<(i64, i64), Error>>;

    fn uploader_content_usage_except<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<i64, Error>>;
}

impl FileStore for noxa_store::Store {
    fn add_file<'a>(&'a self, rec: FileRecord) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move { Ok(noxa_store::Store::add_file(self, &rec).await?) })
    }

    fn get_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<FileRecord, Error>> {
        Box::pin(
            async move { Ok(noxa_store::Store::get_file(self, channel_id, folder, name).await?) },
        )
    }

    fn list_files<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        Box::pin(async move { Ok(noxa_store::Store::list_files(self, channel_id, folder).await?) })
    }

    fn list_file_folders<'a>(
        &'a self,
        channel_id: i64,
    ) -> BoxFuture<'a, Result<Vec<String>, Error>> {
        Box::pin(async move { Ok(noxa_store::Store::list_file_folders(self, channel_id).await?) })
    }

    fn list_file_versions<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        base_name: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileRecord>, Error>> {
        Box::pin(async move {
            Ok(noxa_store::Store::list_file_versions(self, channel_id, folder, base_name).await?)
        })
    }

    fn rename_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            Ok(
                noxa_store::Store::rename_file(
                    self, channel_id, folder, name, new_folder, new_name,
                )
                .await?,
            )
        })
    }

    fn move_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
        new_channel_id: i64,
        new_folder: &'a str,
        new_name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            Ok(noxa_store::Store::move_file(
                self,
                channel_id,
                folder,
                name,
                new_channel_id,
                new_folder,
                new_name,
            )
            .await?)
        })
    }

    fn delete_file<'a>(
        &'a self,
        channel_id: i64,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), Error>> {
        Box::pin(async move {
            Ok(noxa_store::Store::delete_file(self, channel_id, folder, name).await?)
        })
    }

    fn find_file_by_sha<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        excl_folder: &'a str,
        excl_name: &'a str,
    ) -> BoxFuture<'a, Result<Option<FileRecord>, Error>> {
        Box::pin(async move {
            Ok(noxa_store::Store::find_file_by_sha(
                self,
                channel_id,
                sha256,
                excl_folder,
                excl_name,
            )
            .await?)
        })
    }

    fn channel_file_usage<'a>(&'a self, channel_id: i64) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move { Ok(noxa_store::Store::channel_file_usage(self, channel_id).await?) })
    }

    fn uploader_file_usage<'a>(&'a self, uploader: &'a str) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move { Ok(noxa_store::Store::uploader_file_usage(self, uploader).await?) })
    }

    fn file_content_usage<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
    ) -> BoxFuture<'a, Result<(i64, i64), Error>> {
        Box::pin(async move {
            Ok(noxa_store::Store::file_content_usage(self, channel_id, sha256, uploader).await?)
        })
    }

    fn uploader_content_usage_except<'a>(
        &'a self,
        channel_id: i64,
        sha256: &'a str,
        uploader: &'a str,
        folder: &'a str,
        name: &'a str,
    ) -> BoxFuture<'a, Result<i64, Error>> {
        Box::pin(async move {
            Ok(noxa_store::Store::uploader_content_usage_except(
                self, channel_id, sha256, uploader, folder, name,
            )
            .await?)
        })
    }
}
