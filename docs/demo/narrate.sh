# Sourced by demo.tape before recording starts. Not part of the demo itself.
#
# scene TITLE [LINE...]: clear the screen and print a step title with a few
# lines of explanation, so each step of the recording says what it shows.
scene() {
    clear
    printf '\n  \033[1;38;5;209m%s\033[0m\n\n' "$1"
    shift
    for line in "$@"; do
        printf '  \033[38;5;250m%s\033[0m\n' "$line"
    done
    printf '\n'
}

# A short, colored prompt that keeps the commands readable.
PS1='\[\033[1;38;5;114m\]❯\[\033[0m\] '
