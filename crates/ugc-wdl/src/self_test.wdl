
version 1.2

workflow hello_caller {
    input {
        # default resolved relative to this WDL source file (source-relative input path)
        File names = "names.txt"
        # supplied as a URI to exercise File download
        File remote_names
        # supplied as a URI to exercise Directory download
        Directory reference_data
    }

    scatter (name in read_lines(names)) {
        call hello { input: name, reference_data }
    }

    output {
        Array[String] messages = hello.message
        Array[Directory] message_directories = hello.message_directory
        Array[Int] reference_file_counts = hello.reference_file_count
        # remote_names is alyssa_ben.txt: a "#" header line plus the two names
        Int remote_names_lines = length(read_lines(remote_names))
    }
}

task hello {
    input {
        env String name
        Directory reference_data
    }
    env String greeting = "Hello"

    command <<<
        set -euo pipefail
        find "~{reference_data}" -type f > reference_files
        mkdir "$name"
        printf '%s, %s!\n' "$greeting" "$name" \
            | tee "$name/message.txt" >&2
    >>>

    output {
        String message = read_string(name + "/message.txt")
        Directory message_directory = name
        Int reference_file_count = length(read_lines("reference_files"))
    }

    requirements {
        container: "ubuntu:22.04"
        memory: "1 GiB"
    }
}
