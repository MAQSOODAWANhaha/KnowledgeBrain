//! Regression coverage for the self-hosted Paddle wire format.
use docparser::{
    ConvertInput, ReadResult, StructuredSourceLocator, convert_with, rewrite_images_with_contract,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

const RED_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const GREEN_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNg+M8AAAICAQB7CYF4AAAAAElFTkSuQmCC";

#[path = "../../../test-support/paddle_pdf.rs"]
mod paddle_pdf;
use paddle_pdf::sample_pdf;

async fn replay(
    file_name: &str,
    payload: Value,
    bytes: Vec<u8>,
) -> (Result<ReadResult, docparser::ConvertError>, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("POST /layout-parsing "));
        let mut length = None;
        loop {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        let response = payload.to_string();
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()
    });
    let overrides = HashMap::from([("paddleocr_vl_endpoint".into(), endpoint)]);
    let parsed = convert_with(ConvertInput {
        engine: "paddleocr_vl",
        file_name,
        file_type: file_name.rsplit('.').next().unwrap(),
        is_url: false,
        bytes,
        url: "",
        title: "",
        overrides: &overrides,
    })
    .await;
    (parsed, server.join().unwrap())
}

#[tokio::test]
async fn paddle_keeps_page_order_and_both_occurrences_of_a_crop_name() {
    let pages = json!({"errorCode":0, "result":{"layoutParsingResults":[
        {"markdown":{"text":"第一 页\n![crop](imgs/crop.png)", "images":{"imgs/crop.png":RED_PNG}}},
        {"markdown":{"text":"第二 页\n![crop](imgs/crop.png)", "images":{"imgs/crop.png":format!("data:image/png;base64,{GREEN_PNG}")}}}
    ]}});
    let (result, request) = replay("two.pdf", pages, sample_pdf()).await;
    let parsed = result.unwrap();
    let (markdown, blobs, _) = rewrite_images_with_contract(&parsed).await.unwrap();
    assert_eq!(blobs.len(), 2, "each page references different pixels");
    let (first, second) = markdown.split_once("第二 页").unwrap();
    assert!(first.contains("第一 页"));
    assert!(
        blobs
            .iter()
            .any(|(hash, _)| first.contains(hash) && !second.contains(hash))
    );
    assert!(
        blobs
            .iter()
            .any(|(hash, _)| second.contains(hash) && !first.contains(hash))
    );
    for ordinal in [0, 1] {
        assert!(parsed.structured_source_units.iter().any(|unit| matches!(&unit.locator, StructuredSourceLocator::Page {page_ordinal,..} if *page_ordinal == ordinal)));
    }
    assert_eq!(request["fileType"], 0);
    assert_eq!(request["mergeTables"], true);
    assert_eq!(request["restructurePages"], true);
}

#[tokio::test]
async fn paddle_keeps_image_only_page_available_for_ocr() {
    let payload = json!({"errorCode":0, "result":{"layoutParsingResults":[
        {"markdown":{"text":"", "images":{"imgs/only.png":RED_PNG}}}
    ]}});
    let input = hex::decode("89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de0000000c49444154789c63f8cfc0000003010100c9fe92ef0000000049454e44ae426082").unwrap();
    let (result, req) = replay("scan.png", payload, input).await;
    let parsed = result.unwrap();
    let (md, blobs, _) = rewrite_images_with_contract(&parsed).await.unwrap();
    assert!(!blobs.is_empty(), "the image must survive ingestion");
    assert!(
        blobs.iter().any(|(digest, _)| md.contains(digest)),
        "the Worker schedules OCR from Markdown image references"
    );
    assert_eq!(req["fileType"], 1);
}

#[tokio::test]
async fn paddle_refuses_provider_errors_and_empty_or_orphaned_pages() {
    for payload in [
        json!({"errorCode":23,"errorMsg":"upstream failed","markdown":"unrelated fallback text"}),
        json!({"errorCode":0,"result":{"layoutParsingResults":[]}}),
        json!({"errorCode":0,"result":{"layoutParsingResults":[{"markdown":{"text":"only first page"}}]}}),
        json!({"result":{"layoutParsingResults":[{"prunedResult":{"page_index":1},"markdown":{"text":"second"}},{"markdown":{"text":"first"}}]}}),
        json!({"errorCode":0,"result":{"layoutParsingResults":[{"markdown":{"text":" \n ","images":{}}},{"markdown":{"text":"","images":{}}}]}}),
        json!({"errorCode":0,"result":{"layoutParsingResults":[{"markdown":{"text":"![evidence](imgs/a.png)","images":{}}},{"markdown":{"text":"","images":{}}}]}}),
    ] {
        let (parsed, _) = replay("two.pdf", payload.clone(), sample_pdf()).await;
        assert!(
            parsed.as_ref().map_or(true, |r| !r.error.is_empty()),
            "{payload} returned successful empty or unsupported evidence: {parsed:?}"
        );
    }
}

#[tokio::test]
async fn paddle_maps_only_unambiguous_layout_text_on_its_own_page() {
    let layout = json!({"width":100,"height":80,"page_index":0,"parsing_res_list":[
        {"block_content":"额定功率","block_bbox":[10,20,60,40]},
        {"block_content":"重复行","block_bbox":[5,44,90,50]}
    ]});
    let payload = json!({"result":{"layoutParsingResults":[
        {"prunedResult":layout,"markdown":{"text":"额定功率\n重复行\n重复行"}},
        {"markdown":{"text":"第二页"}}
    ]}});
    let (result, _) = replay("two.pdf", payload, sample_pdf()).await;
    let parsed = result.unwrap();
    let receipt: Value = serde_json::from_str(&parsed.metadata["source_contract"]).unwrap();
    let boxed: Vec<_> = receipt["units"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|unit| unit["page_region"].is_object())
        .collect();
    assert_eq!(
        boxed.len(),
        1,
        "ambiguous repeated text must remain page-only"
    );
    assert_eq!(boxed[0]["physical_locator"]["page_ordinal"], 0);
    assert_eq!(
        boxed[0]["page_region"],
        json!({"left":0.1,"top":0.25,"right":0.6,"bottom":0.5})
    );
    let span = &boxed[0]["rendered_spans"][0];
    assert_eq!(
        &parsed.markdown[span["start_byte"].as_u64().unwrap() as usize
            ..span["end_byte"].as_u64().unwrap() as usize],
        "额定功率"
    );
}
