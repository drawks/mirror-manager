Configuration Files
===================

The Proxmox Offline Mirror configuration file is stored at ``/etc/proxmox-offline-mirror.cfg`` by
default. To use another file, pass ``--config <file>`` or set the
``PROXMOX_OFFLINE_MIRROR_CONFIG`` environment variable. The command-line option takes precedence
and can appear before or after the subcommand.


``proxmox-offline-mirror.cfg``
~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~


Options
^^^^^^^

.. include:: config/mirror/config.rst
