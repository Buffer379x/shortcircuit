-- Links whose destination was last set by an API key: created by a key, or with a host or
-- destination that a key changed. Automatic preview fetches skip them, so a key alone cannot
-- make the server fetch pages and images. Refreshing the preview, or changing the destination,
-- in a browser session removes the hold. Deleting the link removes it too.
CREATE TABLE link_preview_holds (
    link_id INTEGER PRIMARY KEY REFERENCES links(id) ON DELETE CASCADE
) STRICT;
