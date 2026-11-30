# The SSH command reads one literal path from stdin, then runs this fixed
# program with the operation and that path as separate positional arguments.
op=$1
dir=$2
case $HOME in /*) ;; *) echo 'Remote home directory is unavailable' >&2; exit 1 ;; esac
home=${HOME%/}
case $dir in
    '~') path=$HOME ;;
    '~//'*) path=${dir#??} ;; # An absolute component replaces HOME at session.open.
    '~/'*) path=$home/${dir#??} ;;
    /*) path=$dir ;;
    *) path=$home/$dir ;;
esac

# session.open resolves dot components lexically before following symlinks.
# For completion keep the final component literal: '.' is a hidden-name prefix.
if [ "$op" = complete ]; then
    base=${path##*/}
    path=${path%/*}
fi
rest=$path/
parent=
while [ -n "$rest" ]; do
    part=${rest%%/*}
    rest=${rest#*/}
    case $part in
        ''|.) ;;
        ..) parent=${parent%/*} ;;
        *) parent=$parent/$part ;;
    esac
done

if [ "$op" = check ]; then
    if [ -n "$dir" ] && [ -d "${parent:-/}" ]; then printf yes; else printf no; fi
    exit
fi

printf 'dirs\0'
if [ "$dir" = '~' ]; then printf '~/\0'; exit; fi

# A home reached through a symlink has two absolute spellings. Tower records
# both as ~. All lookup paths below are already absolute.
physical_home=$home
if cd -P "$HOME" 2>/dev/null && [ -n "$PWD" ]; then physical_home=${PWD%/}; fi

# Only the final star is a wildcard. The prefix and parent may themselves
# contain glob characters, quotes or spaces. -d follows directory symlinks.
for entry in "$parent"/"$base"*; do
    [ -d "$entry" ] || continue
    case ${entry##*/} in .|..) continue ;; esac
    case $entry in
        "$home") entry='~' ;;
        "$home"/*) entry="~${entry#"$home"}" ;;
        "$physical_home") entry='~' ;;
        "$physical_home"/*) entry="~${entry#"$physical_home"}" ;;
    esac
    printf '%s/\0' "$entry" || exit 1
done
