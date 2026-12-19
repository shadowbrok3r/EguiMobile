# Changelog

## v0.3.1 — 2026-12-19

egui 0.38.1: text renders faster and single-line fields keep their text centered and crisp.

## v0.3.0 — 2026-12-14

Speech models can now be kept in one public folder, ComfyUI/whisper on the phone's storage, so that other apps use the same files instead of keeping their own copy. If a model is installed, Scribe offers once to move it there. Android has to allow it: the button opens the All files access page for Scribe, and the move starts when you come back. The copy is checked before the old one is deleted, the move waits while you record, and it starts again by itself if the app is closed half way. New downloads go to the shared folder too. Without the permission everything stays as it was. Notes and recordings are not moved. A shared copy Scribe cannot use, because it is damaged, a different version or made for another phone, is named in Settings and never replaces Scribe's own. If you cancel the move it does not start again by itself. Removing a model in Settings now says which folder it goes from and when other apps may be using it.

## v0.2.2 — 2026-11-11

A note's screen is rearranged. The player moved to a bar at the bottom that is always in view, with the buttons beside it gathered into two menus: Share (Copy, Share text, Share file, Share audio) and More (Pin, Transcribe again, Delete). The text scrolls in its own area, at most about 70% of the screen, and Speakers, Transcript and Timeline fold away under their headings. Each speaker has a colour: it bands their turns in the text and marks their rows in the timeline and their name under Speakers. The timeline lights the part being played, and tapping the text puts the cursor on the word you tapped instead of at the end.

## v0.2.1 — 2026-11-11

New: Share file on a note sends its text as a .txt attachment through the share sheet, instead of pasting a long transcript into a message. It is the note's own file from Documents/Scribe, brought up to date first, so nothing is duplicated.

## v0.2.0 — 2026-11-11

Each finished note's text is now also saved as a text file in Documents/Scribe on the phone, named by date and title, so a transcript can be attached anywhere without copying it. The file follows the note's edits and stays if the note is deleted; notes you already have get theirs on first launch. Switch it off under Settings > Transcription. New: speakers are told apart. After a recording is transcribed its voices are compared on the NPU and each speaker's turns are labelled Speaker 1, Speaker 2; open Speakers on a note to name them or to set how many there are. It leans towards fewer speakers and gives each transcript segment to one person, so quick exchanges can be merged. Settings > Debug > Self-test now also checks the speaker model.

## v0.1.0 — 2026-11-10

First release. Voice notes transcribed on the phone's NPU with Whisper: record with the screen off or the app swiped away, and the text appears as you speak. Every recording is kept as a WAV, so any note can be transcribed again later with another model or language. Models download under Settings (173 MB to 1.88 GB, use Wi-Fi). Not yet run on a phone: if no text appears, Settings > Debug > Self-test says why.
