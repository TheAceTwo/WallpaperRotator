# Running the Linux CI jobs on your own server

CI's Linux jobs can run on your own Docker server instead of GitHub's machines:
the tests, the app-name check and the Linux build check. The Windows builds and
everything in **Release** stay on GitHub, because they need Windows and Mac
machines and the release must not depend on your server being up.

Until you set the `LINUX_RUNNER` variable (step 3), nothing changes: every job
keeps running on GitHub. If your server is ever down, delete the variable and
CI goes back to GitHub's machines.

Pull requests always run on GitHub's machines. This repository is public, so
anyone can open a pull request, and its code must never run on your server.

## 1. Make a token for the runner

GitHub → your picture → **Settings → Developer settings → Personal access tokens
→ Fine-grained tokens → Generate new token**:

- **Repository access:** Only select repositories → `WallpaperRotator`
- **Permissions → Repository → Administration:** Read and write
  (GitHub has no narrower permission for registering a runner. It also allows
  changing this repository's settings and even deleting it, so guard the token.)
- **Expiration:** pick a date, e.g. 90 days or a year, and renew it then.

Copy the token. Don't put it in the repository or paste it anywhere public.

## 2. Add the runner in Portainer

**Stacks → Add stack**, name it `wallpaperrotator-runner`, paste this, then
under **Environment variables** add `RUNNER_PAT` with the token from step 1:

```yaml
services:
  runner:
    image: myoung34/github-runner:ubuntu-jammy
    restart: always
    environment:
      RUNNER_SCOPE: repo
      REPO_URL: https://github.com/TheAceTwo/WallpaperRotator
      ACCESS_TOKEN: ${RUNNER_PAT}
      RUNNER_NAME_PREFIX: cody-server
      LABELS: cody-server
      # A fresh container for every job: nothing from one build leaks into the next.
      EPHEMERAL: "true"
      DISABLE_AUTO_UPDATE: "true"
      # Remove the token from the environment before any job starts.
      UNSET_CONFIG_VARS: "true"
```

Deploy it. After a minute it shows up under the repository's **Settings →
Actions → Runners** as *Idle*.

Don't add the Docker socket (`/var/run/docker.sock`) to this container: none of
the jobs need it, and it would give a job control of every container on the
server.

## 3. Turn it on

Repository **Settings → Secrets and variables → Actions → Variables → New
repository variable**:

- **Name:** `LINUX_RUNNER`
- **Value:** `cody-server`

The next push to `main` runs the Linux jobs on your server.

## Also recommended

Repository **Settings → Actions → General → Fork pull request workflows from
outside collaborators:** *Require approval for all external contributors*.
