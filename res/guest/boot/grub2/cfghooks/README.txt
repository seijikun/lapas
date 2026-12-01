This folder contains hooks for the boot menu (grub.cfg) of the clients.

The LAPAS server generates grub.cfg on every boot request. At specific points it sources the hook files
from this folder, so their GRUB commands run as if they were written into grub.cfg at that point:

- init: sourced after LAPAS' own settings (default entry, timeout, serial console), right before the
  menu entries start.

The hooks are only created by LAPAS if they are missing: your changes are kept across finalizations.