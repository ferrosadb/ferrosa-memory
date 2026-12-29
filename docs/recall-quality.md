# How search results are improved

`search` asks several sources, gives each a weight, and puts their results in one list. This
page explains the sources that go beyond the words of an entry, and the work that the server
does in the background.

[Store, find, connect and forget](tutorials/using-memory/using-memory.adoc) shows how to
search. [Configure Ferrosa Memory](tutorials/configuration/configuration.adoc) lists every
weight and setting.

## Sources that are on

| Source | What it finds |
| --- | --- |
| Words | Entries, conversations and documents that contain the words |
| Sound | Entries with a name that sounds like the question |
| Meaning | Entries that say the same in other words. It needs an embedding model. |
| Links | Entries that are linked to what was found. It is on when links exist. |

The output of `fmem search` starts with the sources that found something. `leg fanout` is
the name for this part.

## Sources that you switch on

These have no weight until you set one with `fmem tune set`:

| Source | Setting | What it finds |
| --- | --- | --- |
| Facts that end | `fusion.foresight_weight` | Facts stored with `set_foresight`, only while they are valid |
| Scenes | `fusion.scene_weight` | Groups of entries that belong together, with a summary |
| Profiles | `fusion.profile_weight` | A summary of a session |

### Facts that end

`set_foresight` stores a fact with `valid_from`, `valid_until` or both. Search leaves the
fact out before the first date and after the second. Use it for a code freeze, a
deadline or a temporary rule. An ordinary entry stays valid until you replace it.

### Scenes

When a session has groups of three or more related entries, the server makes a scene from each
group. A search that finds the scene also returns the entries in it, even
those that would not match by themselves.

### Profiles

The server also writes a profile for each session: its scenes, the repository, the
branch and the task.

## Work in the background

The server looks at regular intervals for sessions with new entries. For each one it

1. lowers the weight of links that nothing has confirmed for a while,
2. links entries that occur together,
3. makes scenes and
4. updates the profile of the session.

It does this by itself. The tool `consolidate` asks for it at once, for example at the end of
a session. The section `[consolidation]` of the configuration controls it, and
`enabled = false` switches it off.

## Ratings

`feedback` rates the results of the last search. Good results rank higher next time in the same
folder, and bad ones lower.
