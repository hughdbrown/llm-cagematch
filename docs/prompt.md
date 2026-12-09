# Purpose
Make an application that pits the output of two or more LLMs against each other.
The LLMs are given the same prompt. They work in separate directories in series on the prompt and have to produce their best results.
The quality of the results are judged by another LLM.

# Stack
- Rust 1.100
- clap crate for command line arguments
- some crate for config file reading

# Skills applied in development
- hdb-rust-developer
- ponytail

# Skills applied to models
- for UI tasks: hallmark

# Config file
- list of competing LLM models
- judge model

# Limitations
- LLMs do not see directories of competing models

