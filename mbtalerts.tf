terraform {
  backend "s3" {
    bucket = "jluszcz-tf-state"
    key    = "mbtalerts"
    region = "us-east-2"
  }
}

# Sourced from environment variables named TF_VAR_${VAR_NAME}
variable "aws_region" {}

variable "calendar_id" {
  default = ""
}

variable "calendar_ids" {
  default = ""
}

variable "service_acct_key" {}

provider "aws" {
  region = var.aws_region
}

// Run every 3 hours
resource "aws_cloudwatch_event_rule" "schedule" {
  name                = "mbtalerts-schedule"
  schedule_expression = "rate(3 hours)"
}

resource "aws_cloudwatch_event_target" "schedule_target" {
  rule = aws_cloudwatch_event_rule.schedule.name
  arn  = module.lambda.function_arn
}

resource "aws_lambda_permission" "cw_execution" {
  statement_id  = "mbtalerts-AllowExecutionFromCloudWatch"
  action        = "lambda:InvokeFunction"
  function_name = module.lambda.function_arn
  principal     = "events.amazonaws.com"
  source_arn    = aws_cloudwatch_event_rule.schedule.arn
}

data "aws_iam_policy_document" "bedrock" {
  statement {
    actions = ["bedrock:InvokeModel"]
    # Cross-region inference profiles route through multiple regions, so the wildcard region is required.
    # Both the foundation model and inference profile ARNs are needed: the profile is what gets invoked,
    # and it in turn routes to the underlying foundation model.
    resources = [
      "arn:aws:bedrock:*::foundation-model/anthropic.claude-haiku-5-5",
      "arn:aws:bedrock:*:*:inference-profile/us.anthropic.claude-haiku-5-5",
    ]
  }
}

resource "aws_iam_policy" "bedrock" {
  name   = "mbtalerts.bedrock"
  policy = data.aws_iam_policy_document.bedrock.json
}

resource "aws_iam_role_policy_attachment" "bedrock" {
  role       = module.lambda.role_name
  policy_arn = aws_iam_policy.bedrock.arn
}

module "lambda" {
  source = "git::https://github.com/jluszcz/lambda-utils.git?ref=v1.0.0"

  name              = "mbtalerts"
  description       = "Sync MBTA Alerts against Google Calendars"
  github_repository = "jluszcz/mbtalerts"
  timeout           = 60

  environment = merge(
    {
      GOOGLE_SERVICE_ACCOUNT_KEY = var.service_acct_key
    },
    var.calendar_ids != "" ? { GOOGLE_CALENDAR_IDS = var.calendar_ids } : { GOOGLE_CALENDAR_ID = var.calendar_id }
  )
}

moved {
  from = aws_lambda_function.mbtalerts
  to   = module.lambda.aws_lambda_function.this
}

moved {
  from = aws_cloudwatch_log_group.log_group
  to   = module.lambda.aws_cloudwatch_log_group.this
}

moved {
  from = aws_iam_role.role
  to   = module.lambda.aws_iam_role.lambda
}

moved {
  from = aws_iam_role_policy_attachment.basic_execution_role_attachment
  to   = module.lambda.aws_iam_role_policy_attachment.basic_execution
}

moved {
  from = aws_iam_policy.github_deploy
  to   = module.lambda.aws_iam_policy.github_deploy
}

moved {
  from = aws_iam_role.github_deploy
  to   = module.lambda.aws_iam_role.github_deploy
}

moved {
  from = aws_iam_role_policy_attachment.github_deploy
  to   = module.lambda.aws_iam_role_policy_attachment.github_deploy
}
