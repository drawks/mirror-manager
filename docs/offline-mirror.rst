Offline Repository Mirrors
==========================

Offline repository mirrors are pointing to APT repositories, for example from Proxmox VE, Proxmox
Backup Server or Debian. After the initial setup, you can mirror all the available packages locally.
They are organized by creating point-in-time snapshots of the repositories. Those snapshots can then
be exported to a configured medium.

Setting Up a Mirror
-------------------

First, either run the ``setup`` wizard (``proxmox-offline-mirror setup``), or the
``config mirror add`` command.

.. tip:: The quickest way to set up all relevant repositories for a Proxmox solution is to use the
   ``setup`` wizard. Choose the product when adding a mirror and confirm the question regarding
   auto-adding the Debian base repos.

.. note:: To be able to access and mirror a product's enterprise repository,
   ``proxmox-offline-mirror`` requires both an active product subscription key and a Proxmox
   Offline Mirror subscription (see :ref:`setup_offline_key`).


For example, to manually add a mirror entry for the Debian Bookworm security repository, the
following command can be used:

.. code-block:: console

  proxmox-offline-mirror config mirror add \
   --id debian-bookworm-security \
   --architectures amd64 \
   --architectures all \
   --repository 'deb http://deb.debian.org/debian-security bookworm-security main contrib non-free' \
   --key-path /etc/apt/trusted.gpg.d/debian-archive-bookworm-security-automatic.gpg \
   --sync true \
   --verify true \
   --base-dir /path/to/mirror/base-dir

.. note:: The `base-dir` directory can be shared by mirrors for repositories that have common
   contents to avoid storing files more than once. For example, having a single base directory
   for all mirrors referencing Proxmox repositories is recommended.

.. note:: The `all` architecture is meant for architecture independent packages, not for all
   possible architectures. It is almost always sensible to add it in addition to the host-specific
   architecture.

Syncing a Mirror
----------------

To create the first (and subsequent) snapshots, the following command can be used:

.. code-block:: console

  proxmox-offline-mirror mirror snapshot create debian-bookworm-security

.. note:: Depending on the parameters used and the size of the original repository, creating a
  snapshot can take both time and require significant disk space. This is especially true for the
  initial snapshot, as subsequent ones will re-use unchanged package files and indices.

Reducing Mirror Scope
---------------------

There are different mechanisms for reducing a mirror's scope (and correspondingly, the amount of
traffic and disk space required to keep it synced):

- architecture filters
- components (as part of the `repository` specification)
- package name and section filters

By default, only packages for the architectures `all` (see note above) and `amd64` are mirrored.

Optionally, it's possible to set up filters for downloaded binary or source packages via the
`--skip-packages` and `--skip-sections` options. The package filters support globbing, for example
`linux-image-*` will skip all packages with a name starting with `linux-image-`. The section
filters match the full value, or the value prefixed with the package's component (for example,
`games` will match both the section `games`, as well as `non-free/games` in a packages index of the
`non-free` component).

Some examples for packages and section filters:

- `--skip-packages 'linux-image-*'` - filter Debian linux kernel image packages
- `--skip-sections 'games'` - filter sections containing game packages
- `--skip-sections 'debug'` - filter sections containing debug information

If you want to skip all debugging related packages (which might not always be
in the `debug` section mentioned in the example above), the following set of
filters should work:

.. code-block::

 --skip-packages '*-dbgsym' \
 --skip-packages '*-dbg' \
 --skip-packages '*-debug' \
 --skip-sections debug

Please refer to https://packages.debian.org/bookworm/ for a list of Debian archive sections and
their contents.

.. note::

   Proxmox releases based on Debian Bookworm and Trixie ship their debug symbol (``-dbgsym``)
   packages in a dedicated repository, so the filters above do not apply to them. To have the
   debug symbols offline, mirror that repository like any other Proxmox repository: component
   ``<product>-dbgsym`` at ``https://dbgsym.proxmox.com/debian/<product>``, for example
   ``pve-dbgsym`` at ``https://dbgsym.proxmox.com/debian/pve``.

Space Management
----------------

After removing a snapshot with ``proxmox-offline-mirror mirror snapshot remove``, a
``proxmox-offline-mirror mirror gc`` invocation is needed to trigger the garbage collection to
actually remove any contents from the underlying hard link pool that are no longer needed.

Global Options
--------------

``--config <path>``
  Path to the mirroring config file. Can be placed anywhere on the command line
  (before or after the subcommand). If omitted, the ``PROXMOX_OFFLINE_MIRROR_CONFIG``
  environment variable is used, falling back to ``/etc/proxmox-offline-mirror.cfg``.

.. _env_vars :

Environment Variables
---------------------


``PROXMOX_OFFLINE_MIRROR_CONFIG``
  Path to the mirroring config file, if ``--config`` is not given. Defaults to
  ``/etc/proxmox-offline-mirror.cfg``.

``ALL_PROXY``
  When set, proxmox-offline-mirror uses the specified HTTP proxy for all
  HTTP(s) connections. Currently only HTTP proxies are supported. Valid proxy
  configurations have the following format:
  `[http://][user:password@]<host>[:port]`. Default `port` is 1080, if not
  otherwise specified.

.. Note:: The proxy server must allow ``HTTP CONNECT`` for all ports that are used
   to connect to mirrors (e.g. port 80 for HTTP mirrors). For Squid,
   the appropriate configuration parameter is ``http_access allow CONNECT <acl>``
   (http://www.squid-cache.org/Doc/config/http_access/). By default, Squid only
   allows ``HTTP CONNECT`` for port 443.
