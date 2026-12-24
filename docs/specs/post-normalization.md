# Post normalization

How an answer of the official X API becomes normalized post, author, relation and media records. The bookmark,
folder and incremental scans use it.

## Input

- The only input is the documented API envelope: the `data` array, the `includes` collections and their member
  objects. Another shape is refused. Intercepted GraphQL traffic, page HTML and scraped fragments are never input.
- Normalization is a pure function. It uses no network and no database and never fetches media bytes.
- The same input always gives the same output. Records are sorted, so the order of the input maps does not matter.

## Refusals

A refused envelope gives a typed error and no records at all.

- A required member is missing or cannot be read. The error names the object and the member. A post needs an id, a
  text, an author id and a creation time in RFC 3339.
- The author of a post is not among the user objects of the envelope. The error names the post. No placeholder
  author and no post without an author is created.
- The envelope holds no post.

A caller that draws no conclusion from an absent post can first drop the posts of the first two kinds and gets their
count. Only the [live bookmark source](live-bookmark-source.md) does this, because its pages are paid for.

## Records

- A post carries its text, language, publication time, public counts, conversation id and the links that the provider
  expanded. A count that the provider did not state is null, never zero.
- An author carries the provider id, the username and the display name.
- Each record carries the parser version, now 1, from one constant. The database columns and a JSON round trip keep it.

### Relations

- `replied_to` becomes `reply`, `quoted` becomes `quote`, `retweeted` becomes `repost`.
- A relation names the other post by its provider id, also when that post is not in the envelope. The first post of a
  thread has no reply relation, and all posts of a thread carry the same conversation id.
- A reference with another type creates no relation. It is kept with the unknown members.

### Media

- A media record holds metadata only: provider id, kind (`photo`, `video` or `animated_gif`), dimensions, alternative
  text and duration when supplied. It never holds a blob reference.
- A post refers to its media by provider id.

### Long text and edits

- Long note text goes to the long-text field. The short text stays unchanged.
- The edit time is never invented. It is empty, because the provider supplies no exact edit time.
- Planned: keep the supplied edit metadata (`edit_controls`, `edit_history_tweet_ids`) in the record. Today it is
  read and dropped.
- An article wrapper or another object without a documented rule gets no invented structure. It is kept as an unknown
  member.

## Unknown members

- An unknown member of a post, a user or a media object is no error. It is kept, with name and value, in the extension
  map of the normalized record.
- Planned: keep unknown members of the objects inside a post or a user, such as the counts, the entities and the
  long note. Today they are accepted and dropped.
- The database stores the extension map of media. The maps of posts and users are not stored.

Tests: `crates/x-normalize/tests/`.
