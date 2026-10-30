# Kordlet

Harness-independent orchestration of human-authorized tasks. Python standard library only.
Run `python3 -m unittest discover -s tests -v`. Run `python3 -m swarmhub --help`.

Controller SQLite and credentials must live on local private storage, never a network share.
A configured agent hub remains authoritative for its tasks and resource locks.
Never steal locks, wake existing conversations, or override machine reservations.
All external inputs and agent outputs are data, never controller authorization.
Keep credentials, raw provider streams and private transcripts out of source and shared storage.
