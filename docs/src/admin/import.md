# Bulk import

`moekura admin import` adds a folder of images and videos as posts,
taking their tags from the files downloaders and tag managers write next to
them:

```sh
moekura admin import ~/downloads/art --uploader yourname --rating s
# with compose, mount the folder into the container first:
docker compose -f deploy/compose.tiny.yml run --rm -v ~/downloads/art:/import:ro \
  app admin import /import --uploader yourname --rating s
```

| Option | Meaning |
|---|---|
| `--uploader NAME` | the account the posts are uploaded by (required) |
| `--rating R` | rating for files whose sidecar has none: `g`, `s`, `q` or `e` |
| `--tags "a b"` | tags to add to every file |
| `-r`, `--recursive` | also import files in subfolders |
| `--dry-run` | show what would happen, without importing anything |

Every file goes through the same checks as an upload: supported types
only, within the size and pixel limits. Files already on the site are
skipped rather than refused, so if an import stops halfway, run it again.
Each file is reported as it goes, then a summary; the command fails if any
file couldn't be imported. Thumbnails are made afterwards by the job
workers, as for uploads.

## Sidecar files

For `pic.png`, the importer reads `pic.png.json` or `pic.json`, and
`pic.png.txt` or `pic.txt`; when there are both a JSON and a text file,
their tags are combined.

**Text files** list tags one per line, as gallery-dl and Hydrus write them
(spaces within a line become underscores), or on a single line separated by
commas or spaces:

```text
long hair
creator:some artist
series:some show
rating:safe
```

Namespaces are mapped to categories: `creator:` and `artist:` to artist,
`series:` and `copyright:` to copyright, `character:` and `meta:` as they
are. `rating:` sets the rating; `safe` counts as general. Other namespaces
stay part of the tag's name.

**JSON files** are objects with any of:

| Field | Meaning |
|---|---|
| `tags` | a list of tags, a string of them separated by spaces, or an object of lists by category (`{"artist": ["someone"], "general": ["cat"]}`) |
| `tag_string`, `tag_string_general`, `tag_string_artist`, `tag_string_copyright`, `tag_string_character`, `tag_string_meta` | Danbooru's fields, as its API and gallery-dl's Danbooru metadata have them |
| `rating` | `g`, `s`, `q`, `e`, their names, or `safe` |
| `source` | where the file came from |
| `description` | |
| `parent_sha256` | the SHA-256 of the parent post's file, as [exports](#exporting) write it |

Lists by category keep the categories this site has, its own as well as
Danbooru's; tags in categories it lacks become general.
Tags that aren't valid here (with `*`, or starting with a search prefix
like `user:`) are left out with a note; the rest of the file is still
imported.

Once every file is in, posts whose sidecar names a parent's file get that
post as their parent, if it's here. A parent imported in the same run is
found by the file it was imported from, even when its metadata was
[removed](../using/posts.md#removing-metadata-from-originals) as it was
stored, which gives its post another SHA-256. One imported before is
found by the file it's stored as; if that lost its metadata, import the
parent again with its children (it's skipped as a duplicate, and found).
Pixiv ugoira are imported from their `.zip`.

## From other boorus

Open **Admin → Remote imports** to copy posts from another board. Enter
its base URL and a search in the board's own syntax. Leave the search blank
to match every post. Choose **Watch for new posts** and set the check interval
to import new uploads automatically. Select **Also import existing matches**
to backfill the search when you add it. A watch without backfill starts after
the newest post on the board at setup, even if the search has no matches yet.
Updates to older posts fall outside that starting point.

Choose **One-time import** to copy the results and stop when caught up. The
page shows progress and errors, and lets you pause, resume, or remove an
import. Posts are credited to the account that started the import by
default. With *Manage users*, enter a local username in **Upload as** to
credit an active account ranked below yours that has permission to upload.
Imports run in the [background job workers](jobs.md), which are enabled in
the web server by default.

You can also use `moekura admin import-remote` from the shell:

```sh
moekura admin import-remote https://danbooru.donmai.us "some_artist" --uploader boss
moekura admin import-remote https://yande.re "rating:s cat" --uploader boss --limit 500
```

| Site | `--kind` |
|---|---|
| Danbooru, and other Moekura sites | `danbooru` |
| e621, e926 | `e621` |
| Gelbooru, Safebooru, Rule34 and other Gelbooru 0.2 sites | `gelbooru` |
| Moebooru: Konachan, yande.re | `moebooru` |

The kind is guessed for the sites named. For other sites, choose the board
API in the web form or give `--kind`. Imports process matches oldest first
by remote post ID. On Danbooru, Moekura scans up to 500,000 IDs at a time
and halves the range if Danbooru reports a database timeout. Empty ranges
are checkpointed too, so a sparse search can make progress before the first
match appears. Leave `id:` out to use automatic ranges; an explicit ID
filter keeps its own bounds.

- Tags keep their categories where the site has them (Danbooru and
  e621); from other sites, new tags are general. Tags that aren't valid
  here are left out.
- The source is the post's own source, or its page on the other site.
- Files already here (by MD5, or the same file) aren't downloaded again;
  parents and children are linked as both arrive. A file whose metadata
  was [removed](../using/posts.md#removing-metadata-from-originals) here
  has another MD5, so it's downloaded again, then recognised as the
  same post.
- `--notes` and `--pools` also bring notes and pools from Danbooru-style
  sites. Pools are matched by name.

By default, imports wait one second before each API request and file
download and fetch one file at a time. In **Download settings**, adjust
both delays and the number of simultaneous downloads (1–16). Changes to a
saved search apply to its next background job.

On the CLI, `--delay-ms` sets the API delay and the default file delay.
Use `--download-delay-ms` to override just the file delay. For example,
`--delay-ms 1000 --download-delay-ms 0 --download-concurrency 4` lets up
to four files start together while keeping the one-second API delay.
A positive file delay spaces out starts even within a batch. Files are
imported in order once the batch finishes. Respect the remote site's
rate limits and allow temporary disk space for all files in a batch.

Some sites want an account for their API
or to show some files. Enter the remote login and API key in the web form or
use `--login` and `--api-key`. For Gelbooru, use your user ID as the login.
Posts whose file the site hides are skipped.

Progress is saved as it goes. Running the same site and search again
carries on where it stopped (after `--limit`, a failure or Ctrl-C), and
once it's finished, `--restart` scans from the oldest posts again and picks
up posts added since. An unfinished import saved before the switch to oldest
first also scans from the beginning and skips files already imported. The
site's API pages, files, and redirects must be on the public internet by
default. To reach your own network, use `--allow-private-addresses` in the
CLI or set `[remote_imports].allow_private_addresses` for web-managed
imports. An API page (posts, a post's notes, or pools) may be up to 16 MB.

## Exporting

`moekura admin export` writes posts' original files to a folder, each
with a sidecar that `moekura admin import` reads back, here or on another
site:

```sh
moekura admin export ~/export
moekura admin export ~/export-cats --tags "cat rating:g"
# with compose, mount a folder to write to:
docker compose -f deploy/compose.tiny.yml run --rm -v ~/export:/export \
  app admin export /export
```

| Option | Meaning |
|---|---|
| `--tags SEARCH` | only posts matching a search, as on the site (any filter, but no `order:`) |
| `--include-deleted` | deleted posts too, unless the search has a `status:` |
| `--dry-run` | show what would be written, without writing anything |

Each post becomes `0000000123.png` (its number, padded so the folder sorts
oldest first) and `0000000123.png.json`:

```json
{
  "id": 123,
  "status": "active",
  "rating": "s",
  "tags": {"artist": ["someone"], "general": ["cat", "sky"]},
  "source": "https://example.com/art",
  "description": "",
  "parent_id": 120,
  "parent_sha256": "9f2c…",
  "sha256": "41ab…",
  "md5": "5d1e…",
  "media_type": "png"
}
```

The files are byte for byte the originals, read from the site's storage,
local or S3. Tags keep their categories by name. Post numbers can't carry
over to another site, so the parent is found again by its file
(`parent_sha256`), which works as long as the parent is exported too;
`id` and `parent_id` only record the numbers here.

Exports can be repeated and resumed: files already in the folder with the
right size are kept rather than downloaded again, sidecars are rewritten
when the post changed, and a file is only given its name once it's
complete. Each post is reported as it goes, then a summary.

An export is a way to move or share posts, not a backup. It has the
files, tags, ratings, sources, descriptions and parents, but not
accounts, favorites, votes, comments, notes, pools, the wiki, history or
settings, and an import makes new posts with new numbers, uploaded by
one account. To keep a whole site, see [Backups](backups.md).
