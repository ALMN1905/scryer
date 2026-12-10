-- Page a selected set of titles by title and file without scanning the catalog.
CREATE INDEX idx_media_files_title_id_nfo_page ON media_files (title_id, id);
