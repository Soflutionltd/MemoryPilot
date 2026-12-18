fn run(
    start: Instant,
    questions: Vec<String>,
    mut search: impl FnMut(&str) -> Result<(Vec<usize>, bool), Box<dyn std::error::Error>>,
) -> Check {
    assert_eq!(questions.len(), 1000);
    println!(
        "{}",
        serde_json::json!({"ready_us":start.elapsed().as_micros()})
    );
    for pass in 0..2 {
        for (index, question) in questions.iter().enumerate() {
            let clock = Instant::now();
            let (rank, abstain) = search(question)?;
            let us = clock.elapsed().as_micros();
            println!(
                "{}",
                serde_json::json!({"index":index,"pass":pass,"rank":rank,"abstain":abstain,"us":us,"elapsed_us":start.elapsed().as_micros()})
            );
        }
    }
    Ok(())
}
