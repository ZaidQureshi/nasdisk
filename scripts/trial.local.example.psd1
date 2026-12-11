# Defaults for the trial scripts' NAS settings. Copy this file to
# trial.local.psd1 (git-ignored) in the same folder and fill in your own.
@{
    # The NAS's iSCSI portal address.
    NasPortal = '192.0.2.10'
    # The test LUN's target name on the NAS.
    NasTarget = 'iqn.2005-10.org.freenas.ctl:nasdisk-test'
    # The CHAP user name the NAS expects from this PC.
    NasUser   = 'mypc'
    # The test LUN's SCSI serial number (nasdisk list-disks shows it).
    NasSerial = '0123456789abcdef'
    # An SSH login on the NAS that may run zfs get, for the TRIM checks.
    NasSsh    = 'admin@192.0.2.10'
    # The zvol behind the test LUN, for the TRIM and rollback checks.
    Zvol      = 'tank/nasdisk/test'
    # setup-drive.ps1: the dataset under which it makes the drive's zvol.
    NasParent = 'tank/nasdisk'
}
