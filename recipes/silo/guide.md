# Silo: your own media server

Set up Silo, a self-hosted media server for films and series with its own apps and a Jellyfin-compatible API.

Silo is a **pre-release** (its makers say so): settings and the database may change between versions. For a settled server use [Jellyfin](jellyfin.md). Both can run side by side and read the same share.

**Not tested on hardware yet.** Nothing on this page has been run on a real server.

## Before you start
- A running server with bulk storage ([Storage and disks](storage-and-disks.md)).
- Some room on the SSD pool: the image, the database and the transcode files live there.

## Set up Silo

```bash
sudo hs recipe silo
```

The recipe asks **where it runs** (`lxc`: a container `silo` of its own with Docker inside; `docker`: an app in the container `docker`) and for the **share name** (default `media`, under `/bulk/shares`). It makes the folders `movies`, `series`, `audiobooks` and `ebooks` there. Silo reads the share and cannot change it.

It starts the image `ghcr.io/silo-server/silo-server:0.24`, which has PostgreSQL and Redis inside. The tag follows the 0.24 patch releases; a new minor version comes with an update of this recipe.

## First visit
Open the address the recipe prints (port 8090) **at once**: until the setup is finished, anyone on your network can make the admin account. Then add your libraries from `/mnt/media/movies` and `/mnt/media/series`.

## Ports
| Port | What |
| --- | --- |
| 8090 | web page and Silo apps |
| 8097 | Jellyfin-compatible API (point a Jellyfin or Emby app here) |
| 13379 | Audiobookshelf-compatible API |
| 8094/udp | direct streaming |

The usual 8096 and 13378 stay free for the Jellyfin and Audiobookshelf recipes. In the `lxc` mode you can choose the port of the web page; the others are fixed.

## Graphics card
- `lxc` mode: the recipe passes the NVIDIA card, or else the processor's Intel or AMD chip, into the container. With an NVIDIA card, check the transcoding setting in Silo's admin pages.
- `docker` mode: the recipe never adds a device to `docker`. It uses a card only when `docker` has one already.

## Where the data is
- `lxc` mode: `/opt/silo` inside the container `silo`.
- `docker` mode: `recipes/silo` in the share `apps` (`/shares/apps/recipes/silo` in `docker`).

The file `.env` there holds `SECRET_KEY`. It encrypts the keys Silo stores (for example for online services). Keep a copy outside the server: without it they are lost. The recipe writes it once and never changes it.

## Backup
The recipe puts the container in the nightly backup and writes a database dump right before it, to `/var/backups/hs/silo/silo.pgdump`. Silo also makes its own backups (see its admin pages). In the `docker` mode the container `docker` must be in the backup: `hs backup ct docker on`.

## Check that it worked
- The page on port 8090 answers and you can log in.
- A film in `movies` shows up after a library scan and plays.

## Update and remove
- Update: run `sudo hs recipe silo` again; it pulls the newest 0.24 image. Make a backup first: Silo's database changes are not undone by going back.
- Remove in `lxc` mode: `sudo hs ct silo remove` deletes the container with its database. Your films stay.
- Remove in `docker` mode (the settings stay in the folder):

```bash
sudo hs ct docker exec bash -c 'cd /shares/apps/recipes/silo && docker compose -p silo down'
```

## If something goes wrong
| Symptom | Cause | Fix |
| --- | --- | --- |
| The page does not answer | The first start prepares the database | Wait a few minutes, then look at the logs below |
| Films are missing | The library was not scanned, or Silo cannot read the files | Scan in Silo; check the folder's permissions |

Logs in `lxc` mode:

```bash
sudo hs ct silo exec docker logs silo --tail 50
```

## Next
- [Jellyfin](jellyfin.md)
- [Audiobookshelf](audiobookshelf.md)
