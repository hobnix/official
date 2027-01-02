# Set up Hobnix Agents

Hobnix Agents has Claude Code work on GitHub issues, each task in a virtual machine of its own, and opens a pull request that you review and merge.

Not tested on hardware yet.

## Before you start
- a server with Hobnix 0.15.0-beta.2 or newer, the `agents` package installed and a ZFS pool for virtual machines
- a GitHub App that you own, installed only on the repositories the agents work in; note its app id and installation id
- your GitHub user id (the number `id` at `https://api.github.com/users/<login>`)
- a rule on each repository that only a person merges into the base branch: set it before any key goes on the server

## Use the web page
The page **System > Agents** does the steps below: **Change settings**, **GitHub App private key**, **Set up network**, **Build image**, **Sign in** and **Run a tick**, plus the form **Automatic runs**. Each change shows its plan first. Setting up the network, building the image, starting the sign-in VM and a run are background jobs: follow them on the Tasks tab, where a failure says why. The sign-in itself needs the server's terminal. Not tested on hardware yet.

## Set the values
Run each command with your own value.

```bash
sudo hs ext agents set app-id <app-id>
```

```bash
sudo hs ext agents set installation-id <installation-id>
```

```bash
sudo hs ext agents set owners <user-id>
```

```bash
sudo hs ext agents set repositories <owner>/<name>
```

```bash
sudo hs ext agents set uplink <bridge>
```

```bash
sudo hs ext agents set pool <pool>
```

`uplink` is the bridge of your network that has internet access. Only the marks, answers and reviews of the users in `owners` count.

## Fit the server's memory
Each running task takes a VM with 4 GiB of memory and a 4 GiB swap file on its own disk. One task runs at a time. With room for a second one, allow two:

```bash
sudo hs ext agents set slots 2
```

No task VM is started unless the server has its memory free and 2 GiB beside it, and the storage pool 20 GiB. Until then the task waits, and the page names the reason under `problems`.

Whether 4 GiB is enough depends on what a task builds. Beyond it the VM swaps, which is slower. A task VM can get more memory, up to 32 GiB:

```bash
sudo hs ext agents set memory 6
```

The swap file can be 1 to 16 GiB, or 0 for none:

```bash
sudo hs ext agents set swap 8
```

Memory and swap size apply to task VMs made from then on. A value you set earlier stays, and so does the former default of 8 GiB if you had set any value before. To get 4 GiB then:

```bash
sudo hs ext agents set memory 4
```

Not tested on hardware yet.

## Give it the App key
The private key of your GitHub App is a `.pem` file. Store it, then delete the copy on the server.

```bash
sudo hs pkg secret set agents app-key < <key-file>
```

## Make the closed network
The task VMs get a network of their own. From it they reach one thing: a proxy that lets through a short list of hosts, such as GitHub and the Claude service.

```bash
sudo hs ext agents setup
```

The command can be run again at any time. No VM starts while the network differs from what the command makes, also after a change by hand.

## Build the image of the task VMs
The image holds Claude Code, git, and the tools that the tests of the Hobnix repositories call. Building it takes a while and needs the internet. Run it again about once a month.

```bash
sudo hs ext agents image
```

## Sign in to Claude
Start the sign-in VM. The command prints the two commands for the next step.

```bash
sudo hs ext agents signin
```

```bash
sudo incus exec agent-signin --user 1000 --group 1000 -t -- agents-login
```

Claude Code shows a link: open it in your browser, sign in, and paste the code back. Then stop the VM.

```bash
sudo incus stop agent-signin
```

## Let it run by itself
A run takes up an issue when it is labelled `agent:ready` by a user in `owners` **and** assigned to one of them. An issue with the label that is not taken is named on the page under `not-taken`, with the reason.

The field `**Scope:**` of an issue says which paths the change may touch. Write plain paths, separated by commas: `scripts/backup.sh, tests/`. Words make the scope unknown, and then no other task of that repository starts while this one works. A task that waits for an answer, the usage limit, a pause or a merge holds back only tasks whose declared paths overlap its own. Not tested on hardware yet.

With automatic runs on, a run happens every two minutes:

```bash
sudo hs ext agents set automatic on
```

The page shows `last-run`. A run of the timer is not a job. What happens to a task is an event: an issue taken, work started, a question, a pull request, done or failed. To turn the runs off again:

```bash
sudo hs ext agents set automatic off
```

A run that is already under way finishes. A task that runs goes on in its VM until you pause or cancel it. Not tested on hardware yet.

## Know the risks
- A task spends the usage of your Claude account. Use your own account only.
- An allowed host can still carry data out of a task VM.
- Read every pull request before you merge it. Do not keep secrets in CI that a pull request can read.

## Check that it worked

```bash
sudo hs ext agents settings
```

```bash
sudo hs ext agents tick
```

`settings` shows your values. `tick` answers `not-configured` with the names that are missing, `no-key` without the App key, and `ran` once it looked at the issues.

## If something goes wrong
| Symptom | Cause | Fix |
| --- | --- | --- |
| `set first: uplink, pool` | `setup` needs both values | set them and run `setup` again |
| `the task network is not as it must be` | the network was changed or only half made | run `sudo hs ext agents setup` |

## Next
- [Containers and apps](containers-and-apps.md)
