#!/usr/bin/perl
#
# Create a small RPM-MD repository for proxmox-offline-mirror regression tests.
#
# Usage:
#   setup-test-rpm-repo.pl <fixture-dir>
#   setup-test-rpm-repo.pl <fixture-dir> --add-package <name> <version>
#
# The signed repo is written below repo/rpm. Unsigned and checksum-damaged variants are copied
# to repo/rpm-unsigned and repo/rpm-bad-package for the HTTP regression tests.

use v5.36;

use Digest::SHA qw(sha256_hex);
use File::Copy qw(copy);
use File::Path qw(make_path);
use File::Spec;
use IO::Compress::Gzip qw(gzip $GzipError);

use PVE::Tools qw(run_command file_get_contents file_set_contents);

my $outdir = shift @ARGV // die "Usage: $0 <fixture-dir> [--add-package <name> <version>]\n";
my $repo_dir = "$outdir/repo/rpm";
my ($add_name, $add_version);
if (@ARGV) {
    my $flag = shift @ARGV;
    die "unknown option '$flag'\n" if $flag ne '--add-package';
    $add_name = shift @ARGV // die "--add-package requires <name> <version>\n";
    $add_version = shift @ARGV // die "--add-package requires <name> <version>\n";
    die "unexpected arguments\n" if @ARGV;
}

my $key_file = "$outdir/keys/test-key.sec";
die "missing APT fixture signing key $key_file\n" if !-f $key_file;

make_path("$repo_dir/Packages");
if (!-f "$repo_dir/repodata/repomd.xml") {
    create_package('demo', '1.0-1', 'x86_64');
    create_package('common', '1.0-1', 'noarch');
    create_package('foreign', '1.0-1', 'aarch64');
}
create_package($add_name, $add_version, 'x86_64') if defined($add_name);

generate_repository();
create_variants();

sub create_package($name, $version, $architecture) {
    my $path = "$repo_dir/Packages/$name-$version.$architecture.rpm";
    file_set_contents($path, "test rpm: $name $version $architecture\n");
}

sub package_records() {
    opendir(my $dh, "$repo_dir/Packages") or die "opendir Packages: $!\n";
    my @names = sort grep { /\.rpm$/ } readdir($dh);
    closedir($dh);

    return map {
        my ($name, $version, $architecture) =
            /^(.+?)-(\d[\w.+~-]*)\.(x86_64|noarch|aarch64)\.rpm$/
            or die "unexpected test RPM filename '$_'\n";
        my $path = "$repo_dir/Packages/$_";
        my $data = file_get_contents($path);
        {
            name => $name,
            version => $version,
            architecture => $architecture,
            path => "Packages/$_",
            size => length($data),
            checksum => sha256_hex($data),
        };
    } @names;
}

sub generate_repository() {
    make_path("$repo_dir/repodata");
    my $primary = '';
    my @records = package_records();
    for my $record (@records) {
        my ($version, $release) = split /-/, $record->{version}, 2;
        $release //= '1';
        $primary .=
            qq{  <package type="rpm">\n}
            . qq{    <name>$record->{name}</name>\n}
            . qq{    <arch>$record->{architecture}</arch>\n}
            . qq{    <version epoch="0" ver="$version" rel="$release"/>\n}
            . qq{    <checksum type="sha256" pkgid="YES">$record->{checksum}</checksum>\n}
            . qq{    <location href="$record->{path}"/>\n}
            . qq{    <size package="$record->{size}"/>\n}
            . qq{  </package>\n};
    }
    $primary = qq{<?xml version="1.0" encoding="UTF-8"?>\n<metadata packages="}
        . scalar(@records) . qq{">\n$primary</metadata>\n};
    my $primary_path = "$repo_dir/repodata/primary.xml";
    my $compressed_path = "$repo_dir/repodata/primary.xml.gz";
    file_set_contents($primary_path, $primary);
    my $compressed = '';
    gzip \$primary => \$compressed, Minimal => 1
        or die "failed to gzip primary metadata: $GzipError\n";
    file_set_contents($compressed_path, $compressed);

    my $repomd =
        qq{<?xml version="1.0" encoding="UTF-8"?>\n}
        . qq{<repomd xmlns="http://linux.duke.edu/metadata/repo">\n}
        . qq{  <revision>1</revision>\n}
        . qq{  <data type="primary">\n}
        . qq{    <checksum type="sha256">} . sha256_hex($compressed) . qq{</checksum>\n}
        . qq{    <open-checksum type="sha256">} . sha256_hex($primary) . qq{</open-checksum>\n}
        . qq{    <location href="repodata/primary.xml.gz"/>\n}
        . qq{    <size package="} . length($compressed) . qq{"/>\n}
        . qq{    <open-size package="} . length($primary) . qq{"/>\n}
        . qq{  </data>\n}
        . qq{</repomd>\n};
    my $repomd_path = "$repo_dir/repodata/repomd.xml";
    file_set_contents($repomd_path, $repomd);
    unlink("$repomd_path.asc") if -e "$repomd_path.asc";
    run_command(
        ['sq', 'sign', '--signer-file', $key_file, '--signature-file', "$repomd_path.asc", $repomd_path],
        quiet => 1,
    );
}

sub copy_tree($source, $target) {
    make_path($target);
    opendir(my $dh, $source) or die "opendir $source: $!\n";
    for my $entry (grep { $_ ne '.' && $_ ne '..' } readdir($dh)) {
        my $from = File::Spec->catfile($source, $entry);
        my $to = File::Spec->catfile($target, $entry);
        if (-d $from) {
            copy_tree($from, $to);
        } else {
            copy($from, $to) or die "copy $from to $to: $!\n";
        }
    }
    closedir($dh);
}

sub create_variants() {
    for my $variant (qw(rpm-unsigned rpm-bad-package)) {
        my $target = "$outdir/repo/$variant";
        File::Path::remove_tree($target) if -d $target;
        copy_tree($repo_dir, $target);
    }

    unlink("$outdir/repo/rpm-unsigned/repodata/repomd.xml.asc")
        or die "unlink unsigned signature: $!\n";
    my ($rpm) = glob("$outdir/repo/rpm-bad-package/Packages/*.rpm");
    die "no RPM package for corrupt variant\n" if !defined($rpm);
    file_set_contents($rpm, "corrupt package data\n");
}
