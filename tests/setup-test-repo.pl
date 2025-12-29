#!/usr/bin/perl
#
# Create a minimal signed APT repository for testing proxmox-offline-mirror.
#
# Produces:
#   $outdir/repo/  - APT repository (two packages) to be served via HTTP
#   $outdir/keys/  - OpenPGP keypair (test-key.pub from sq)
#
# Usage: setup-test-repo.pl <output-dir>

use v5.36;

use Digest::SHA qw(sha256_hex sha512_hex);
use File::Path qw(make_path remove_tree);
use File::Temp qw(tempdir);

use PVE::Tools qw(run_command file_set_contents file_get_contents);

my $outdir = $ARGV[0] // die "Usage: $0 <output-dir>\n";
my $repo_dir = "$outdir/repo";
my $key_dir = "$outdir/keys";
my $suite = 'testing';
my $component = 'main';
my $arch = 'amd64';

for my $cmd (qw(sq ar tar gzip dpkg-scanpackages)) {
    system("command -v $cmd >/dev/null 2>&1") == 0
        or die "ERROR: $cmd not found\n";
}

remove_tree($outdir) if -d $outdir;
make_path("$repo_dir/pool/main", $key_dir);

my $key_file = "$key_dir/test-key.sec";
my $rev_file = "$key_dir/test-key.rev";
my $pub_file = "$key_dir/test-key.pub";

run_command(
    [
        'sq',
        'key',
        'generate',
        '--shared-key',
        '--userid',
        'POM Test <test@example.com>',
        '--expiration',
        'never',
        '--cipher-suite',
        'rsa2k',
        '--without-password',
        '--output',
        $key_file,
        '--rev-cert',
        $rev_file,
    ],
    quiet => 1,
);

# `keyring filter` is marked experimental as of sq 1.3 and its syntax has changed across sq
# releases before, adapt here if a newer sq breaks it
run_command(
    [
        'sq', 'keyring', 'filter', '--experimental', '--to-cert', '--output', $pub_file, $key_file,
    ],
    quiet => 1,
);

# A second, unrelated keypair that does NOT sign the repository, exported as a public cert. Used
# to test that signature verification rejects a repo signed by a different key.
my $wrong_sec = "$key_dir/test-wrong-key.sec";
my $wrong_pub = "$key_dir/test-wrong-key.pub";

run_command(
    [
        'sq',
        'key',
        'generate',
        '--shared-key',
        '--userid',
        'POM Wrong <wrong@example.com>',
        '--expiration',
        'never',
        '--cipher-suite',
        'rsa2k',
        '--without-password',
        '--output',
        $wrong_sec,
        '--rev-cert',
        "$key_dir/test-wrong-key.rev",
    ],
    quiet => 1,
);

run_command(
    [
        'sq', 'keyring', 'filter', '--experimental', '--to-cert', '--output', $wrong_pub,
        $wrong_sec,
    ],
    quiet => 1,
);

sub create_deb($name, $version, $desc) {
    my $dir = tempdir(CLEANUP => 1);

    make_path("$dir/control");
    file_set_contents("$dir/control/control", <<"CTRL");
Package: $name
Version: $version
Architecture: $arch
Maintainer: Test <test\@example.com>
Installed-Size: 1
Section: misc
Priority: optional
Description: $desc
CTRL
    run_command(['tar', 'czf', "$dir/control.tar.gz", '-C', "$dir/control", 'control'], quiet => 1);

    make_path("$dir/data");
    run_command(['tar', 'czf', "$dir/data.tar.gz", '-C', "$dir/data", '.'], quiet => 1);

    file_set_contents("$dir/debian-binary", "2.0\n");

    my $debfile = "$repo_dir/pool/main/${name}_${version}_${arch}.deb";
    run_command(
        ['ar', 'rcs', $debfile, "$dir/debian-binary", "$dir/control.tar.gz", "$dir/data.tar.gz"],
        quiet => 1,
    );

    return $debfile;
}

create_deb('test-foo', '1.0-1', 'First test package');
create_deb('test-bar', '2.0-1', 'Second test package');

my $dist_dir = "$repo_dir/dists/$suite/$component/binary-$arch";
make_path($dist_dir);

my $packages_rel = "dists/$suite/$component/binary-$arch/Packages";
run_command(
    "cd '$repo_dir' && dpkg-scanpackages --arch '$arch' pool/main > '$packages_rel' 2>/dev/null",
    quiet => 1,
);
# dpkg-scanpackages stops at SHA256, add the SHA512 that archives built with reprepro or dak
# carry as well, so a package is filed under both digest directories of the pool.
my @stanzas = split(/\n\n/, file_get_contents("$repo_dir/$packages_rel"));
for my $stanza (@stanzas) {
    my ($package) = $stanza =~ /^Package: (\S+)/m;
    my ($file) = $stanza =~ /^Filename: (\S+)/m;
    my $sha512 = sha512_hex(file_get_contents("$repo_dir/$file"));
    $stanza =~ s/^(SHA256: \S+)$/$1\nSHA512: $sha512/m or die "no SHA256 line for $package\n";
}
file_set_contents("$repo_dir/$packages_rel", join("\n\n", @stanzas));
run_command(['gzip', '-9', '-k', "$dist_dir/Packages"], quiet => 1);

sub find_files($base, $dir, $out) {
    opendir(my $dh, $dir) or die "opendir $dir: $!\n";
    for my $entry (sort readdir $dh) {
        next if $entry =~ /^\./;
        my $full = "$dir/$entry";
        if (-d $full) {
            find_files($base, $full, $out);
        } elsif (-f $full) {
            (my $rel = $full) =~ s{^\Q$base/\E}{};
            push @$out, $rel;
        }
    }
    closedir $dh;
}

sub generate_release($base_dir) {
    my @sha256;
    my @sha512;

    my @files;
    find_files($base_dir, $base_dir, \@files);
    @files = sort @files;

    for my $rel (@files) {
        next if $rel =~ m{(?:^|/)(?:Release|Release\.gpg|InRelease)$};
        my $full = "$base_dir/$rel";
        my $data = file_get_contents($full);
        my $size = length($data);

        push @sha256, sprintf(" %s %16d %s", sha256_hex($data), $size, $rel);
        push @sha512, sprintf(" %s %16d %s", sha512_hex($data), $size, $rel);
    }

    return
        "Suite: $suite\n"
        . "Codename: $suite\n"
        . "Architectures: $arch\n"
        . "Components: $component\n"
        . "SHA256:\n"
        . join("\n", @sha256) . "\n"
        . "SHA512:\n"
        . join("\n", @sha512) . "\n";
}

my $release_content = generate_release("$repo_dir/dists/$suite");
my $release_path = "$repo_dir/dists/$suite/Release";
file_set_contents($release_path, $release_content);

run_command(
    [
        'sq',
        'sign',
        '--signer-file',
        $key_file,
        '--signature-file',
        "$release_path.gpg",
        $release_path,
    ],
    quiet => 1,
);

run_command(
    [
        'sq',
        'sign',
        '--signer-file',
        $key_file,
        '--cleartext',
        '--output',
        "$repo_dir/dists/$suite/InRelease",
        $release_path,
    ],
    quiet => 1,
);

print "Test repository created in $repo_dir\n";
print "Public key: $pub_file\n";
print "Suite: $suite, Component: $component, Arch: $arch\n";
