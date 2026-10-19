#!/usr/bin/perl
#
# Create a minimal signed APT repository for testing proxmox-offline-mirror.
#
# Produces:
#   $outdir/repo/  - APT repository (two packages) to be served via HTTP
#   $outdir/keys/  - OpenPGP keypair (test-key.pub from sq)
#
# Usage:
#   setup-test-repo.pl <output-dir>
#     Create the repository from scratch.
#   setup-test-repo.pl <output-dir> --add-package <name> <version>
#     Add a package to an existing repository and re-sign it, reusing its key. Used to make a
#     later snapshot differ from an earlier one.
#   setup-test-repo.pl <output-dir> --add-source <name> <version>
#     Add a source package (dsc, orig and debian tarball) and regenerate the Sources index. Two
#     versions with the same upstream part share one orig tarball, like in a real archive.
#   setup-test-repo.pl <output-dir> --regenerate
#     Regenerate the indices and the Release file and re-sign it, for files that were added to
#     or removed from the repository's dists tree directly.
#
# Modifiers for either of the two, to produce metadata that is signed but inconsistent:
#   --stale-uncompressed-index
#     Keep the previous Release entries for the uncompressed Packages index, so its digest no
#     longer matches what the freshly generated compressed one decompresses to.
#   --forge-sha256 <package> <hex>
#     Replace the SHA256 of a binary package in the Packages index, keeping its SHA512.

use v5.36;

use Digest::MD5 qw(md5_hex);
use Digest::SHA qw(sha256_hex sha512_hex);
use File::Path qw(make_path remove_tree);
use File::Temp qw(tempdir);

use PVE::Tools qw(run_command file_set_contents file_get_contents);

my $usage =
    "Usage: $0 <output-dir>"
    . " [--add-package <name> <version> | --add-source <name> <version> | --regenerate]"
    . " [--stale-uncompressed-index] [--forge-sha256 <package> <hex>]\n";
my $outdir = shift @ARGV // die $usage;

my ($add_name, $add_version, $add_source, $regenerate, $stale_uncompressed_index, %forge_sha256);
while (@ARGV) {
    my $flag = shift @ARGV;
    if ($flag eq '--add-package' || $flag eq '--add-source') {
        $add_name = shift @ARGV // die "$flag requires <name> <version>\n";
        $add_version = shift @ARGV // die "$flag requires <name> <version>\n";
        $add_source = $flag eq '--add-source';
    } elsif ($flag eq '--regenerate') {
        $regenerate = 1;
    } elsif ($flag eq '--stale-uncompressed-index') {
        $stale_uncompressed_index = 1;
    } elsif ($flag eq '--forge-sha256') {
        my $package = shift @ARGV // die "--forge-sha256 requires <package> <hex>\n";
        $forge_sha256{$package} = shift @ARGV // die "--forge-sha256 requires <package> <hex>\n";
    } else {
        die "unknown option '$flag'\n$usage";
    }
}

my $repo_dir = "$outdir/repo";
my $key_dir = "$outdir/keys";
my $suite = 'testing';
my $component = 'main';
my $arch = 'amd64';

my $key_file = "$key_dir/test-key.sec";
my $rev_file = "$key_dir/test-key.rev";
my $pub_file = "$key_dir/test-key.pub";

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

# Create a source package: the dsc plus an orig tarball derived from the upstream version, shared
# between Debian revisions of it, and a debian tarball per revision.
sub create_source($name, $version) {
    my $dir = tempdir(CLEANUP => 1);
    my ($upstream) = $version =~ /^([^-]+)/;

    my $orig = "$repo_dir/pool/main/${name}_${upstream}.orig.tar.xz";
    if (!-f $orig) {
        make_path("$dir/orig/$name-$upstream");
        file_set_contents("$dir/orig/$name-$upstream/README", "upstream $name $upstream\n");
        run_command(['tar', 'cJf', $orig, '-C', "$dir/orig", "$name-$upstream"], quiet => 1);
    }

    my $debian = "$repo_dir/pool/main/${name}_${version}.debian.tar.xz";
    make_path("$dir/debian/debian");
    file_set_contents("$dir/debian/debian/changelog", "$name ($version) unstable; urgency=low\n");
    run_command(['tar', 'cJf', $debian, '-C', "$dir/debian", 'debian'], quiet => 1);

    my $dsc = "$repo_dir/pool/main/${name}_${version}.dsc";
    my $lines = sub($digest) {
        return join(
            '',
            map {
                my $data = file_get_contents($_);
                sprintf(" %s %d %s\n", $digest->($data), length($data), (split m{/}, $_)[-1])
            } ($orig, $debian),
        );
    };
    file_set_contents(
        $dsc,
        "Format: 3.0 (quilt)\n"
            . "Source: $name\n"
            . "Binary: $name\n"
            . "Architecture: any\n"
            . "Version: $version\n"
            . "Maintainer: Test <test\@example.com>\n"
            . "Standards-Version: 4.6.2\n"
            . "Files:\n"
            . $lines->(\&md5_hex)
            . "Checksums-Sha256:\n"
            . $lines->(\&sha256_hex)
            . "Checksums-Sha512:\n"
            . $lines->(\&sha512_hex),
    );
}

# Write the Sources index for every dsc in the pool. dpkg-scansources would need signed and
# complete dsc files, so generate the stanzas directly from the ones created above, which lets
# the index keep every version of a source package like a real archive does.
sub generate_sources($sources_path) {
    my @stanzas;
    for my $dsc (sort glob("$repo_dir/pool/main/*.dsc")) {
        my $control = file_get_contents($dsc);
        my ($name) = $control =~ /^Source: (\S+)/m;
        my ($version) = $control =~ /^Version: (\S+)/m;
        my $dsc_name = (split m{/}, $dsc)[-1];
        my $files = sub($digest, $field) {
            my ($listed) = $control =~ /^$field:\n((?: .*\n)+)/m;
            return
                sprintf(" %s %d %s\n", $digest->($control), length($control), $dsc_name) . $listed;
        };
        push @stanzas,
            "Package: $name\n"
            . "Format: 3.0 (quilt)\n"
            . "Binary: $name\n"
            . "Architecture: any\n"
            . "Version: $version\n"
            . "Maintainer: Test <test\@example.com>\n"
            . "Standards-Version: 4.6.2\n"
            . "Directory: pool/main\n"
            . "Files:\n"
            . $files->(\&md5_hex, 'Files')
            . "Checksums-Sha256:\n"
            . $files->(\&sha256_hex, 'Checksums-Sha256')
            . "Checksums-Sha512:\n"
            . $files->(\&sha512_hex, 'Checksums-Sha512');
    }
    file_set_contents($sources_path, join("\n", @stanzas));
}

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

# (Re)generate the Packages index and Release file for the current pool contents and sign it.
sub regenerate_repo() {
    my $dist_dir = "$repo_dir/dists/$suite/$component/binary-$arch";
    make_path($dist_dir);

    my $packages_rel = "dists/$suite/$component/binary-$arch/Packages";
    # NOTE: dpkg-scanpackages keeps only the newest version per package by default (hence the
    # silenced "repeated package" warning); --add-package relies on that to turn a version bump
    # into a *changed* index entry, which the regression test asserts verbatim. Don't "fix" this
    # with --multiversion.
    run_command(
        "cd '$repo_dir' && dpkg-scanpackages --arch '$arch' pool/main > '$packages_rel' 2>/dev/null",
        quiet => 1,
    );
    # dpkg-scanpackages stops at SHA256, add the SHA512 that archives built with reprepro or
    # dak carry as well, so a package is filed under both digest directories of the pool.
    my @stanzas = split(/\n\n/, file_get_contents("$repo_dir/$packages_rel"));
    for my $stanza (@stanzas) {
        my ($package) = $stanza =~ /^Package: (\S+)/m;
        my ($file) = $stanza =~ /^Filename: (\S+)/m;
        my $sha512 = sha512_hex(file_get_contents("$repo_dir/$file"));
        $stanza =~ s/^(SHA256: \S+)$/$1\nSHA512: $sha512/m or die "no SHA256 line for $package\n";
        # Advertise a foreign SHA256 for a package while its SHA512 stays correct. A download
        # that is only checked against the strongest digest passes, yet the data does not
        # belong under the SHA256 the index gives for it.
        if (defined($forge_sha256{$package})) {
            $stanza =~ s/^SHA256: \S+/SHA256: $forge_sha256{$package}/m;
        }
    }
    file_set_contents("$repo_dir/$packages_rel", join("\n\n", @stanzas));
    run_command(['gzip', '-9', '-f', '-k', "$dist_dir/Packages"], quiet => 1);

    if (glob("$repo_dir/pool/main/*.dsc")) {
        my $source_dir = "$repo_dir/dists/$suite/$component/source";
        make_path($source_dir);
        generate_sources("$source_dir/Sources");
        run_command(['gzip', '-9', '-f', '-k', "$source_dir/Sources"], quiet => 1);
    }

    my $release_path = "$repo_dir/dists/$suite/Release";
    my $previous_release = -f $release_path ? file_get_contents($release_path) : '';
    my $release = generate_release("$repo_dir/dists/$suite");
    # Keep the old entries for the uncompressed index: the compressed one is new and correct,
    # but what it decompresses to no longer matches the uncompressed reference next to it.
    if ($stale_uncompressed_index) {
        my @old = grep { m{ \Q$component\E/binary-\Q$arch\E/Packages$} }
            split(/\n/, $previous_release);
        die "no previous Release to take the stale entries from\n" if !@old;
        $release =~ s{^ \S+ +\d+ \Q$component\E/binary-\Q$arch\E/Packages$}{shift @old}mge;
    }
    file_set_contents($release_path, $release);

    # sq refuses to overwrite, so clear the previous signatures first
    unlink("$release_path.gpg", "$repo_dir/dists/$suite/InRelease");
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
}

if ($regenerate) {
    regenerate_repo();
    exit 0;
}

if (defined $add_name) {
    if ($add_source) {
        create_source($add_name, $add_version);
    } else {
        create_deb($add_name, $add_version, "Added package $add_name");
    }
    regenerate_repo();
    print "Added $add_name $add_version to $repo_dir\n";
    exit 0;
}

for my $cmd (qw(sq ar tar gzip dpkg-scanpackages)) {
    system("command -v $cmd >/dev/null 2>&1") == 0
        or die "ERROR: $cmd not found\n";
}

remove_tree($outdir) if -d $outdir;
make_path("$repo_dir/pool/main", $key_dir);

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
        'Wrong Key <wrong@example.com>',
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

create_deb('test-foo', '1.0-1', 'First test package');
create_deb('test-bar', '2.0-1', 'Second test package');

regenerate_repo();

print "Test repository created in $repo_dir\n";
print "Public key: $pub_file\n";
print "Suite: $suite, Component: $component, Arch: $arch\n";
